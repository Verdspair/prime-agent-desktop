//! Interactive Agent Topology Canvas (Graph Tab).
//!
//! Visual language contract (ui-design-notes.md, rex-visual-language.md):
//! - Agents are first-class peers: spawn topology and sibling bridges, never call stacks.
//! - Geometry, thin SVG icons, edges and color carry meaning; text is limited to exact values.
//! - Single click selects in place (detail popover), double click focuses the main pane (flow).

use std::cell::RefCell;
use std::collections::HashSet;

use gpui_kit::{
    canvas, div, point, prelude::*, px, AnyElement, Bounds, Context, FontWeight, Hsla,
    MouseButton, Pixels, SharedString,
};

use crate::icons::icon;
use crate::mock::{AgentRole, AgentStatus};
use crate::state::{PaneType, PrimeAgentApp, TileNode};
use crate::theme::ThemePalette;

#[allow(dead_code)]
pub const NODE_W: f32 = 216.0;
#[allow(dead_code)]
pub const NODE_H: f32 = 78.0;
#[allow(dead_code)]
pub const COL_GAP: f32 = 260.0;
#[allow(dead_code)]
pub const ROW_GAP: f32 = 108.0;
#[allow(dead_code)]
pub const MIN_ZOOM: f32 = 0.3;
#[allow(dead_code)]
pub const MAX_ZOOM: f32 = 1.8;

const MONO_FONT: &str = "Maple Mono NF CN";

struct CanvasViewState {
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    dragging: bool,
    drag_moved: bool,
    last_mx: f32,
    last_my: f32,
    origin_x: f32,
    origin_y: f32,
    viewport_w: f32,
    viewport_h: f32,
    viewport_measured: bool,
    fit_pending: bool,
    last_session_count: usize,
    positions: Vec<(f32, f32)>,
}

impl Default for CanvasViewState {
    fn default() -> Self {
        Self {
            pan_x: 0.0,
            pan_y: 0.0,
            zoom: 1.0,
            dragging: false,
            drag_moved: false,
            last_mx: 0.0,
            last_my: 0.0,
            origin_x: 0.0,
            origin_y: 0.0,
            viewport_w: 900.0,
            viewport_h: 560.0,
            viewport_measured: false,
            fit_pending: true,
            last_session_count: 0,
            positions: Vec::new(),
        }
    }
}

thread_local! {
    static VIEW_STATE: RefCell<CanvasViewState> = RefCell::new(CanvasViewState::default());
    static SELECTED_NODE_SESSION: RefCell<Option<usize>> = const { RefCell::new(None) };
}

fn read_selected() -> Option<usize> {
    SELECTED_NODE_SESSION.with(|s| *s.borrow())
}

fn write_selected(sel: Option<usize>) {
    SELECTED_NODE_SESSION.with(|s| *s.borrow_mut() = sel);
}

fn tooltip_for(
    label: impl Into<String>,
) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    let text = label.into();
    move |window, cx| {
        gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
    }
}

fn status_color(p: &ThemePalette, status: &AgentStatus) -> Hsla {
    match status {
        AgentStatus::Running => p.c(&p.running),
        AgentStatus::Idle => p.c(&p.idle),
        AgentStatus::Inactive => p.c(&p.text_faint),
    }
}

fn status_word(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Running => "Running",
        AgentStatus::Idle => "Idle",
        AgentStatus::Inactive => "Inactive",
    }
}

/// Pure Left-to-Right layered tree layout from parent indices.
///
/// - Each depth column is spaced by `COL_GAP`; nodes in a column are stacked by `ROW_GAP`.
/// - Roots (`None`, out-of-range parent, self parent, cycle-unreachable) sit in column 0.
/// - Cycle-safe: `visited` guards both BFS depth assignment and child ordering.
/// - Returns `positions[i] = (x, y)` canvas coordinates for session index `i`.
pub fn compute_layout(parents: &[Option<usize>]) -> Vec<(f32, f32)> {
    let n = parents.len();
    if n == 0 {
        return Vec::new();
    }

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for i in 0..n {
        if let Some(p) = parents[i] {
            if p < n && p != i {
                children[p].push(i);
            }
        }
    }

    let mut depth = vec![usize::MAX; n];
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    let mut visited: HashSet<usize> = HashSet::new();

    // Initial roots: no valid non-self parent. Out-of-range / orphan parents land in column 0.
    for i in 0..n {
        let is_root = match parents[i] {
            None => true,
            Some(p) => p >= n || p == i,
        };
        if is_root {
            depth[i] = 0;
            visited.insert(i);
            queue.push_back(i);
        }
    }

    while let Some(node) = queue.pop_front() {
        let next_d = depth[node].saturating_add(1);
        for &child in &children[node] {
            if !visited.contains(&child) && depth[child] == usize::MAX {
                depth[child] = next_d;
                visited.insert(child);
                queue.push_back(child);
            }
        }
    }

    // Cycle leftovers: break cleanly into column 0 as independent roots (no fake edges).
    for i in 0..n {
        if !visited.contains(&i) || depth[i] == usize::MAX {
            depth[i] = 0;
            visited.insert(i);
        }
    }

    let max_depth = depth.iter().copied().max().unwrap_or(0);
    let mut columns: Vec<Vec<usize>> = vec![Vec::new(); max_depth + 1];
    for i in 0..n {
        columns[depth[i]].push(i);
    }
    for col in &mut columns {
        // Stable order by parent column position first, then original index, so siblings stay adjacent.
        col.sort_by_key(|&idx| {
            let p_rank = parents[idx]
                .and_then(|p| if p < n { Some(p) } else { None })
                .unwrap_or(idx);
            (p_rank, idx)
        });
    }

    let mut out = vec![(0.0_f32, 0.0_f32); n];
    for (d, col) in columns.iter().enumerate() {
        for (row, &idx) in col.iter().enumerate() {
            out[idx] = (
                d as f32 * COL_GAP,
                row as f32 * ROW_GAP,
            );
        }
    }
    out
}

/// Valid spawn edges only: child `i` has a real parent inside `parents` that is neither self nor cyclic orphan.
fn spawn_edges(parents: &[Option<usize>]) -> Vec<(usize, usize)> {
    let n = parents.len();
    let mut edges = Vec::new();
    for i in 0..n {
        if let Some(p) = parents[i] {
            if p < n && p != i {
                edges.push((p, i));
            }
        }
    }
    edges
}

/// Compute centered fit transform for the bounding box of `positions` inside viewport `(vw, vh)`.
fn compute_fit(positions: &[(f32, f32)], vw: f32, vh: f32) -> (f32, f32, f32) {
    if positions.is_empty() || vw <= 1.0 || vh <= 1.0 {
        return (0.0, 0.0, 1.0);
    }
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for &(x, y) in positions {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + NODE_W);
        max_y = max_y.max(y + NODE_H);
    }
    let gw = (max_x - min_x).max(NODE_W);
    let gh = (max_y - min_y).max(NODE_H);
    let pad_x = 48.0;
    let pad_top = 64.0;
    let pad_bottom = 64.0;
    let aw = (vw - pad_x * 2.0).max(120.0);
    let ah = (vh - pad_top - pad_bottom).max(120.0);
    let zoom = (aw / gw).min(ah / gh).clamp(MIN_ZOOM, 1.2);
    let pan_x = (vw - gw * zoom) * 0.5 - min_x * zoom;
    let pan_y = (vh - gh * zoom) * 0.5 - min_y * zoom + (pad_top - pad_bottom) * 0.25;
    (pan_x, pan_y, zoom)
}

fn apply_fit(vs: &mut CanvasViewState) {
    let (px_fit, py_fit, z_fit) = compute_fit(&vs.positions, vs.viewport_w, vs.viewport_h);
    vs.pan_x = px_fit;
    vs.pan_y = py_fit;
    vs.zoom = z_fit;
}

/// Zoom keeping `(anchor_x, anchor_y)` (viewport-local pixel coordinates) stationary.
fn zoom_around(vs: &mut CanvasViewState, new_zoom: f32, anchor_x: f32, anchor_y: f32) {
    let z1 = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    if (z1 - vs.zoom).abs() < 1e-6 {
        vs.zoom = z1;
        return;
    }
    let cx = (anchor_x - vs.pan_x) / vs.zoom;
    let cy = (anchor_y - vs.pan_y) / vs.zoom;
    vs.zoom = z1;
    vs.pan_x = anchor_x - cx * z1;
    vs.pan_y = anchor_y - cy * z1;
}

fn short_model_name(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return "--".to_string();
    }
    let last = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    if last.is_empty() {
        trimmed.to_string()
    } else {
        last.to_string()
    }
}

fn collect_tool_leaves(tree: &TileNode, out: &mut Vec<(String, PaneType)>) {
    match tree {
        TileNode::Leaf { id, pane_type, .. } => {
            if !matches!(pane_type, PaneType::Conversation) {
                out.push((id.clone(), pane_type.clone()));
            }
        }
        TileNode::Split { first, second, .. } => {
            collect_tool_leaves(first, out);
            collect_tool_leaves(second, out);
        }
    }
}

/// Lock Inspect to `agent_idx` in the most suitable tool slot and switch its tab to Inspect (index 0).
fn lock_inspect_on(app: &mut PrimeAgentApp, agent_idx: usize, exclude_pane_hint: usize) {
    app.inspect_state.target_agent_idx = Some(agent_idx);
    let mut tool_leaves: Vec<(String, PaneType)> = Vec::new();
    if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
        collect_tool_leaves(tree, &mut tool_leaves);
    }
    if tool_leaves.is_empty() {
        return;
    }
    // Prefer a non-Graph tool slot so the topology canvas itself stays visible.
    let chosen = tool_leaves
        .iter()
        .find(|(_, pt)| matches!(pt, PaneType::Inspect))
        .or_else(|| tool_leaves.iter().find(|(_, pt)| !matches!(pt, PaneType::Graph)))
        .or_else(|| tool_leaves.first());
    let _ = exclude_pane_hint;
    if let Some((lid, _)) = chosen {
        app.leaf_tool_tabs.insert(lid.clone(), 0);
        app.locked_leaves.insert(lid.clone());
        app.leaf_locked_agents.insert(lid.clone(), agent_idx);
        // Keep render_leaf's `bound_agent` and `resolve_tool_agent` aligned with the locked target so
        // the Inspect pane body renders `agent_idx` even after global focus changes or agent reorders.
        app.bindings.insert(lid.clone(), agent_idx);
        crate::components::tool_link_badge::set_link_mode(
            lid,
            crate::components::tool_link_badge::ToolLinkMode::PinAgent(agent_idx),
        );
    }
}

fn paint_connection(
    window: &mut gpui_kit::Window,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    mx: f32,
    width: f32,
    color: Hsla,
    dash: Option<[f32; 2]>,
) {
    let mut pb = gpui_kit::PathBuilder::stroke(px(width));
    if let Some([a, b]) = dash {
        pb = pb.dash_array(&[px(a), px(b)]);
    }
    pb.move_to(point(px(x1), px(y1)));
    pb.cubic_bezier_to(
        point(px(x2), px(y2)),
        point(px(mx), px(y1)),
        point(px(mx), px(y2)),
    );
    if let Ok(path) = pb.build() {
        window.paint_path(path, color);
    }
}

fn render_node_card(
    s: &crate::mock::AgentSessionData,
    idx: usize,
    x: f32,
    y: f32,
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    focus_agent_idx: usize,
    selected_idx: Option<usize>,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let is_focus = idx == focus_agent_idx || selected_idx == Some(idx);
    let is_running = matches!(s.status, AgentStatus::Running);
    let accent = p.c(&p.accent);
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let border_col = if is_focus {
        accent
    } else if is_running {
        p.c(&p.border_strong)
    } else {
        p.c(&p.border_subtle)
    };

    let left = pan_x + x * zoom;
    let top = pan_y + y * zoom;
    let w = NODE_W * zoom;
    let h = NODE_H * zoom;
    let pad_x = (10.0 * zoom).max(3.0);
    let pad_y = (8.0 * zoom).max(3.0);
    let name_fs = 12.5 * zoom;
    let meta_fs = 10.5 * zoom;
    let dot_sz = 6.5 * zoom;
    let icon_sz = 14.0 * zoom;
    let bar_w = 48.0 * zoom;
    let bar_h = (3.0 * zoom).max(1.5);

    let model_short = short_model_name(&s.model);
    let ctx_text = if s.ctx_label.trim().is_empty() {
        match s.ctx_percent {
            Some(v) => format!("{}%", v),
            None => "--%".to_string(),
        }
    } else {
        s.ctx_label.clone()
    };
    let ctx_pct = s.ctx_percent.map(|v| v.min(100) as f32 / 100.0);
    let status_dot_col = status_color(p, &s.status);
    let status_tip = status_word(&s.status).to_string();
    let node_tip = format!("{} - Click to select, double-click to Focus", s.name);
    let role_icon = match s.role {
        AgentRole::Root => "prime-butterfly",
        AgentRole::Child | AgentRole::Sibling => "cpu",
    };

    let mut bar_track = div()
        .w(px(bar_w))
        .h(px(bar_h))
        .rounded(px(bar_h * 0.5))
        .bg(p.c(&p.border_subtle).alpha(0.7))
        .overflow_hidden();
    if let Some(frac) = ctx_pct {
        bar_track = bar_track.child(
            div()
                .w(px(bar_w * frac))
                .h(px(bar_h))
                .rounded(px(bar_h * 0.5))
                .bg(if frac >= 0.85 { p.c(&p.warning) } else { accent }),
        );
    }

    let node_dbg_sel = format!("agent-graph-node-{}", idx);
    div()
        .id(SharedString::from(format!("agent-graph-node-{}", idx)))
        .debug_selector(move || node_dbg_sel.clone())
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(w))
        .h(px(h))
        .rounded(px(8.0 * zoom))
        .bg(p.c(&p.bg_card))
        .border(px(if is_focus { 1.5 } else { 1.0 } * zoom))
        .border_color(border_col)
        .px(px(pad_x))
        .py(px(pad_y))
        .flex()
        .flex_col()
        .justify_between()
        .cursor_pointer()
        .tooltip(tooltip_for(node_tip))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, ev: &gpui_kit::ClickEvent, _w, cx| {
            cx.stop_propagation();
            if ev.click_count() >= 2 {
                write_selected(None);
                this.open_session_in_main_pane(idx, cx);
            } else {
                write_selected(Some(idx));
                cx.notify();
            }
        }))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px((6.0 * zoom).max(2.0)))
                .child(
                    div()
                        .flex_shrink_0()
                        .child(icon(role_icon, icon_sz, if is_focus { accent } else { text_muted })),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(px(name_fs))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(text_primary)
                        .child(s.name.clone()),
                )
                .child(
                    div()
                    .id(SharedString::from(format!("ag-tip-{}", line!())))
                        .w(px(dot_sz))
                        .h(px(dot_sz))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(status_dot_col)
                        .tooltip(tooltip_for(status_tip)),
                ),
        )
        .child(
            div()
                .w_full()
                .truncate()
                .text_size(px(meta_fs))
                .text_color(text_muted)
                .child(model_short),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px((6.0 * zoom).max(2.0)))
                .child(bar_track)
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(MONO_FONT)
                        .text_size(px(meta_fs))
                        .text_color(text_muted)
                        .child(ctx_text),
                ),
        )
        .into_any_element()
}

fn render_detail_popover(
    s: &crate::mock::AgentSessionData,
    idx: usize,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let accent = p.c(&p.accent);
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let hover_bg = p.c(&p.bg_hover);
    let status_dot_col = status_color(p, &s.status);
    let status_text = status_word(&s.status).to_string();
    let ctx_pct = s.ctx_percent.unwrap_or(0).min(100) as f32 / 100.0;
    let ctx_text = if s.ctx_label.trim().is_empty() {
        format!("{}%", s.ctx_percent.unwrap_or(0))
    } else {
        s.ctx_label.clone()
    };


    div()
        .id("agent-graph-detail-popover")
        .debug_selector(|| "agent-graph-detail-popover".to_string())
        .absolute()
        .left(px(12.0))
        .bottom(px(12.0))
        .w(px(292.0))
        .rounded(px(8.0))
        .bg(p.c(&p.bg_elevated).alpha(0.96))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .p(px(11.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(|_ev, _w, cx: &mut gpui_kit::App| {
            cx.stop_propagation();
        })
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(
                    div()
                    .id(SharedString::from(format!("ag-tip-{}", line!())))
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_full()
                        .flex_shrink_0()
                        .bg(status_dot_col)
                        .tooltip(tooltip_for(status_text.clone())),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(text_primary)
                        .child(s.name.clone()),
                )
                .child(
                    div()
                    .id(SharedString::from(format!("ag-tip-{}", line!())))
                        .w(px(22.0))
                        .h(px(22.0))
                        .rounded(px(5.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |st| st.bg(hover_bg))
                        .tooltip(tooltip_for("Close"))
                        .on_click(cx.listener(|_this, _ev, _w, cx| {
                            cx.stop_propagation();
                            write_selected(None);
                            cx.notify();
                        }))
                        .child(icon("x", 12.0, text_muted)),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(icon("cpu", 12.0, text_muted))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(px(11.0))
                        .text_color(text_primary)
                        .child(s.model.clone()),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(icon("folder", 12.0, text_muted))
                .child(
                    div()
                    .id(SharedString::from(format!("ag-tip-{}", line!())))
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .text_color(text_muted)
                        .tooltip(tooltip_for(s.cwd.clone()))
                        .child(s.cwd.clone()),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(76.0))
                        .h(px(3.5))
                        .rounded(px(2.0))
                        .bg(p.c(&p.border_subtle).alpha(0.7))
                        .overflow_hidden()
                        .child(
                            div()
                                .w(px(76.0 * ctx_pct))
                                .h(px(3.5))
                                .rounded(px(2.0))
                                .bg(accent),
                        ),
                )
                .child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .text_color(text_primary)
                        .child(ctx_text),
                )
                .child(
                    div()
                        .flex_1()
                        .text_right()
                        .text_size(px(10.5))
                        .text_color(if matches!(s.status, AgentStatus::Running) { p.c(&p.running) } else { text_muted })
                        .child(status_text),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .child(popover_btn("graph-pop-focus", "arrow-up-right", "Focus", "Focus in main conversation pane", true, p, cx, move |this, cx| {
                    write_selected(None);
                    this.open_session_in_main_pane(idx, cx);
                }))
                .child(popover_btn("graph-pop-beside", "split-right", "Beside", "Open side by side", false, p, cx, move |this, cx| {
                    write_selected(None);
                    this.open_agent_beside(idx, cx);
                }))
                .child(popover_btn("graph-pop-inspect", "lock", "Inspect", "Lock Inspect to this agent", false, p, cx, move |this, cx| {
                    lock_inspect_on(this, idx, 0);
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn popover_btn<F>(
    id: &'static str,
    icon_name: &'static str,
    label: &str,
    tip_label: &str,
    primary: bool,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
    on_click: F,
) -> AnyElement
where
    F: Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
{
    let accent = p.c(&p.accent);
    let text_col = if primary { accent } else { p.c(&p.text_primary) };
    let hover_bg = p.c(&p.bg_hover);
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .flex_1()
        .h(px(28.0))
        .rounded(px(6.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .cursor_pointer()
        .bg(if primary { accent.alpha(0.14) } else { p.c(&p.bg_input) })
        .border_1()
        .border_color(if primary { accent } else { p.c(&p.border_subtle) })
        .hover(move |st| st.bg(hover_bg))
        .tooltip(tooltip_for(tip_label.to_string()))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _ev, _w, cx| {
            cx.stop_propagation();
            on_click(this, cx);
        }))
        .child(icon(icon_name, 12.0, text_col))
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_col)
                .child(label.to_string()),
        )
        .into_any_element()
}

/// Public entry point for the Graph tab.
pub fn render_agent_graph_canvas(
    app: &crate::state::PrimeAgentApp,
    agent_idx: usize,
    p: &crate::theme::ThemePalette,
    cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    let session_count = app.sessions.len();
    let parents: Vec<Option<usize>> = app.sessions.iter().map(|s| s.parent_idx).collect();
    let positions = compute_layout(&parents);
    let selected_idx = read_selected().filter(|&i| i < session_count);
    let focus_idx = if session_count == 0 { 0 } else { app.focus_agent_idx.min(session_count - 1) };

    // Layout / fit state update (short scoped borrow).
    let (pan_x, pan_y, zoom) = VIEW_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.positions = positions.clone();
        if st.last_session_count != session_count && st.last_session_count != 0 {
            st.fit_pending = true;
        }
        st.last_session_count = session_count;
        if st.fit_pending && (!st.viewport_measured || session_count == 0 || st.positions.is_empty()) {
            apply_fit(&mut st);
            st.fit_pending = st.viewport_measured && st.viewport_w <= 1.0;
        } else if st.fit_pending {
            apply_fit(&mut st);
            st.fit_pending = false;
        }
        if let Some(sel) = selected_idx {
            if st.positions.is_empty() || sel >= st.positions.len() {
                drop(st);
                write_selected(None);
                return VIEW_STATE.with(|c| {
                    let s = c.borrow();
                    (s.pan_x, s.pan_y, s.zoom)
                });
            }
        }
        (st.pan_x, st.pan_y, st.zoom)
    });

    let p_bg = p.c(&p.bg_base);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);
    let border_sub = p.c(&p.border_subtle);

    // 1. Background canvas layer for parent-child Bezier edges + sibling dashed bridges.
    let edges = spawn_edges(&parents);
    let edge_children: Vec<Vec<usize>> = {
        let mut m = vec![Vec::new(); session_count];
        for &(par, ch) in &edges {
            m[par].push(ch);
        }
        m
    };
    let positions_paint = positions.clone();
    let p_edges = p.clone();

    let lines_canvas = canvas(
        move |b: Bounds<Pixels>, _w, _cx| {
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.origin_x = f32::from(b.origin.x);
                st.origin_y = f32::from(b.origin.y);
                let nw = f32::from(b.size.width);
                let nh = f32::from(b.size.height);
                if nw > 1.0 && nh > 1.0 {
                    let size_changed = (st.viewport_w - nw).abs() > 0.5 || (st.viewport_h - nh).abs() > 0.5;
                    st.viewport_w = nw;
                    st.viewport_h = nh;
                    if !st.viewport_measured || (size_changed && st.fit_pending) {
                        st.viewport_measured = true;
                        st.fit_pending = true;
                        apply_fit(&mut st);
                        st.fit_pending = false;
                    }
                }
            });
        },
        move |b: Bounds<Pixels>, _prep: (), window, _cx| {
            let (vp_pan_x, vp_pan_y, vp_zoom) = VIEW_STATE.with(|cell| {
                let st = cell.borrow();
                (st.pan_x, st.pan_y, st.zoom)
            });
            let origin_x = f32::from(b.origin.x);
            let origin_y = f32::from(b.origin.y);
            let screen = |x: f32, y: f32| -> (f32, f32) {
                (origin_x + vp_pan_x + x * vp_zoom, origin_y + vp_pan_y + y * vp_zoom)
            };

            // Sibling dashed bridges between consecutive children of the same parent (top arch).
            let dash_w = (1.0 * vp_zoom).max(0.7);
            for kids in &edge_children {
                for pair in kids.windows(2) {
                    let (a, bidx) = (pair[0], pair[1]);
                    let (ax, ay) = positions_paint[a];
                    let (bx, by) = positions_paint[bidx];
                    if (ay - by).abs() < 2.0 {
                        let (x1, y1) = screen(ax + NODE_W * 0.5, ay);
                        let (x2, y2) = screen(bx + NODE_W * 0.5, by);
                        let lift = (24.0 * vp_zoom).min(30.0);
                        let mut pb = gpui_kit::PathBuilder::stroke(px(dash_w))
                            .dash_array(&[px((4.0 * vp_zoom).max(2.0)), px((4.0 * vp_zoom).max(2.0))]);
                        pb.move_to(point(px(x1), px(y1)));
                        pb.cubic_bezier_to(
                            point(px(x2), px(y2)),
                            point(px(x1 + (x2 - x1) * 0.2), px(y1 - lift)),
                            point(px(x2 - (x2 - x1) * 0.2), px(y2 - lift)),
                        );
                        if let Ok(path) = pb.build() {
                            window.paint_path(path, p_edges.c(&p_edges.sibling).alpha(0.55));
                        }
                    }
                }
            }

            // Spawn edges: horizontal cubic Bezier from parent right-midpoint to child left-midpoint.
            let normal_col = p_edges.c(&p_edges.border_strong).alpha(0.8);
            for &(par, ch) in &edges {
                let (px_c, py_c) = positions_paint[par];
                let (cx_c, cy_c) = positions_paint[ch];
                let (x1, y1) = screen(px_c + NODE_W, py_c + NODE_H * 0.5);
                let (x2, y2) = screen(cx_c, cy_c + NODE_H * 0.5);
                let active = ch == focus_idx || par == focus_idx || Some(ch) == selected_idx || Some(par) == selected_idx;
                let color = if active { accent.alpha(0.9) } else { normal_col };
                let width = if active { 1.5 * vp_zoom } else { 1.2 * vp_zoom };
                let mx = (x1 + x2) * 0.5;
                paint_connection(window, x1, y1, x2, y2, mx, width.max(0.8), color, None);
            }
        },
    )
    .absolute()
    .inset_0()
    .w_full()
    .h_full();

    let mut viewport = div()
        .id(SharedString::from(format!("agent-graph-viewport-{}", agent_idx)))
        .relative()
        .w_full()
        .h_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(p_bg)
        .cursor_grab()
        .on_scroll(cx.listener(move |_this, ev: &gpui_kit::ScrollEvent, _w, cx| {
            let (origin_x, origin_y, old_zoom) = VIEW_STATE.with(|cell| {
                let st = cell.borrow();
                (st.origin_x, st.origin_y, st.zoom)
            });
            let dy = f32::from(ev.delta.pixel_delta(px(48.0)).y);
            let factor = (dy * 0.0018).exp().clamp(0.7, 1.4);
            let ax = f32::from(ev.position.x) - origin_x;
            let ay = f32::from(ev.position.y) - origin_y;
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                zoom_around(&mut st, old_zoom * factor, ax, ay);
            });
            cx.stop_propagation();
            cx.notify();
        }))
        .on_mouse_down(MouseButton::Left, cx.listener(move |_this, ev: &gpui_kit::MouseDownEvent, _w, cx| {
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if ev.click_count >= 2 {
                    st.dragging = false;
                    st.drag_moved = false;
                    st.fit_pending = true;
                    if st.viewport_measured || st.positions.is_empty() {
                        apply_fit(&mut st);
                        st.fit_pending = false;
                    }
                    write_selected(None);
                    cx.notify();
                    return;
                }
                st.dragging = true;
                st.drag_moved = false;
                st.last_mx = f32::from(ev.position.x);
                st.last_my = f32::from(ev.position.y);
            });
            cx.stop_propagation();
        }))
        .on_mouse_move(cx.listener(|_this, ev: &gpui_kit::MouseMoveEvent, _w, cx| {
            let mut changed = false;
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if st.dragging {
                    let dx = f32::from(ev.position.x) - st.last_mx;
                    let dy = f32::from(ev.position.y) - st.last_my;
                    if dx.abs() > 0.5 || dy.abs() > 0.5 {
                        st.pan_x += dx;
                        st.pan_y += dy;
                        st.last_mx = f32::from(ev.position.x);
                        st.last_my = f32::from(ev.position.y);
                        st.drag_moved = true;
                        changed = true;
                    }
                }
            });
            if changed {
                cx.notify();
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(|_this, _ev, _w, _cx| {
            VIEW_STATE.with(|cell| {
                cell.borrow_mut().dragging = false;
            });
        }))
        .on_mouse_up_out(MouseButton::Left, cx.listener(|_this, _ev, _w, _cx| {
            VIEW_STATE.with(|cell| {
                cell.borrow_mut().dragging = false;
            });
        }))
        .child(lines_canvas);

    // Separate background click listener via on_mouse_up to respect drag threshold cleanly.
    viewport = viewport.on_mouse_up(MouseButton::Left, cx.listener(|_this, _ev, _w, cx| {
        let was_drag = VIEW_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            let d = st.drag_moved;
            st.drag_moved = false;
            st.dragging = false;
            d
        });
        if !was_drag {
            write_selected(None);
            cx.notify();
        }
    }));

    let mut content = viewport;

    if session_count == 0 {
        content = content.child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(icon("git-fork", 56.0, p.c(&p.text_faint))),
        );
    } else {
        let mut nodes_layer = div().absolute().inset_0().w_full().h_full();
        for (i, s) in app.sessions.iter().enumerate() {
            if i >= positions.len() {
                break;
            }
            let (x, y) = positions[i];
            nodes_layer = nodes_layer.child(render_node_card(
                s,
                i,
                x,
                y,
                pan_x,
                pan_y,
                zoom,
                focus_idx,
                selected_idx,
                p,
                cx,
            ));
        }
        content = content.child(nodes_layer);
    }

    // 2. Compact top-left toolbar: Fit button + minimal legend dots (no long text).
    let legend_root_color = accent;
    let legend_running_color = p.c(&p.running);
    content = content.child(
        div()
            .id("agent-graph-top-toolbar")
            .absolute()
            .left(px(10.0))
            .top(px(10.0))
            .h(px(30.0))
            .px(px(8.0))
            .rounded(px(8.0))
            .bg(p.c(&p.bg_card).alpha(0.92))
            .border_1()
            .border_color(border_sub)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                cx.stop_propagation();
            })
            .on_click(|_ev, _w, cx: &mut gpui_kit::App| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("agent-graph-fit-top")
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |st| st.bg(p.c(&p.bg_hover)))
                    .tooltip(tooltip_for("Refresh and Fit to screen"))
                    .on_click(cx.listener(|_this, _ev, _w, cx| {
                        cx.stop_propagation();
                        VIEW_STATE.with(|cell| {
                            let mut st = cell.borrow_mut();
                            st.fit_pending = true;
                            apply_fit(&mut st);
                            st.fit_pending = false;
                        });
                        cx.notify();
                    }))
                    .child(icon("refresh", 13.0, text_muted)),
            )
            .child(
                div()
                    .id(SharedString::from(format!("ag-tip-{}", line!())))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .tooltip(tooltip_for("Root agent"))
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded_full()
                            .bg(legend_root_color),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(text_muted)
                            .child("root"),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("ag-tip-{}", line!())))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .tooltip(tooltip_for("Running agent"))
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded_full()
                            .bg(legend_running_color),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(text_muted)
                            .child("running"),
                    ),
            ),
    );

    // 3. Bottom-right zoom bar: [-] [85%] [+] [maximize].
    let zoom_pct = format!("{}%", (zoom * 100.0).round() as u32);
    let hover_bg_p = p.c(&p.bg_hover);

    let step_zoom = |factor: f32| {
        cx.listener(move |_this: &mut PrimeAgentApp, _ev, _w, cx| {
            cx.stop_propagation();
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let (ax, ay) = (st.viewport_w * 0.5, st.viewport_h * 0.5);
                let target = st.zoom * factor;
                zoom_around(&mut st, target, ax, ay);
            });
            cx.notify();
        })
    };

    content = content.child(
        div()
            .id("agent-graph-zoom-toolbar")
            .absolute()
            .right(px(12.0))
            .bottom(px(12.0))
            .h(px(32.0))
            .px(px(4.0))
            .rounded(px(8.0))
            .bg(p.c(&p.bg_card).alpha(0.94))
            .border_1()
            .border_color(border_sub)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                cx.stop_propagation();
            })
            .on_click(|_ev, _w, cx: &mut gpui_kit::App| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("agent-graph-zoom-out")
                    .w(px(26.0))
                    .h(px(24.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |st| st.bg(hover_bg_p))
                    .tooltip(tooltip_for("Zoom out"))
                    .on_click(step_zoom(1.0 / 1.2))
                    .child(icon("minus", 12.0, text_muted)),
            )
            .child(
                div()
                    .id("agent-graph-zoom-reset")
                    .min_w(px(44.0))
                    .h(px(24.0))
                    .px(px(4.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .font_family(MONO_FONT)
                    .text_size(px(10.5))
                    .text_color(text_muted)
                    .hover(move |st| st.bg(hover_bg_p))
                    .tooltip(tooltip_for("Reset to 100%"))
                    .on_click(cx.listener(|_this, _ev, _w, cx| {
                        cx.stop_propagation();
                        VIEW_STATE.with(|cell| {
                            let mut st = cell.borrow_mut();
                            let (ax, ay) = (st.viewport_w * 0.5, st.viewport_h * 0.5);
                            zoom_around(&mut st, 1.0, ax, ay);
                        });
                        cx.notify();
                    }))
                    .child(zoom_pct),
            )
            .child(
                div()
                    .id("agent-graph-zoom-in")
                    .w(px(26.0))
                    .h(px(24.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |st| st.bg(hover_bg_p))
                    .tooltip(tooltip_for("Zoom in"))
                    .on_click(step_zoom(1.2))
                    .child(icon("plus", 12.0, text_muted)),
            )
            .child(
                div()
                    .id("agent-graph-zoom-fit")
                    .w(px(26.0))
                    .h(px(24.0))
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |st| st.bg(hover_bg_p))
                    .tooltip(tooltip_for("Fit to screen"))
                    .on_click(cx.listener(|_this, _ev, _w, cx| {
                        cx.stop_propagation();
                        VIEW_STATE.with(|cell| {
                            let mut st = cell.borrow_mut();
                            st.fit_pending = true;
                            apply_fit(&mut st);
                            st.fit_pending = false;
                        });
                        cx.notify();
                    }))
                    .child(icon("maximize", 12.0, text_muted)),
            ),
    );

    // 4. Detail popover for the selected agent (single click).
    if let Some(sel) = selected_idx {
        if let Some(s) = app.sessions.get(sel) {
            content = content.child(render_detail_popover(s, sel, p, cx));
        }
    }

    content.into_any_element()
}



