//! Interactive Agent Topology Canvas (Graph Tab).
//!
//! Visual language contract (ui-design-notes.md, rex-visual-language.md):
//! - Agents are first-class peers: spawn topology and sibling bridges, never call stacks.
//! - Geometry, thin SVG icons, edges and color carry meaning; text is limited to exact values.
//! - Single click selects in place (detail popover), double click focuses the main pane (flow).
//!
//! Performance architecture:
//! - Data flow: Workspace/All scopes only query the currently connected desktop daemon socket
//!   (never enumerate or connect to host CLI / worker sockets). Inventory fetches run on a
//!   background worker thread with bounded timeouts and publish only when data fingerprints change.
//! - View model cache: merged + deduplicated nodes and resolved parent indices are cached by a
//!   cheap O(N) integer content fingerprint, never rebuilt on pan/zoom or unrelated repaints.
//! - Layout cache: Sugiyama longest-path layering + median-barycenter crossing reduction +
//!   PAVA non-overlap + DSU component packing with incremental position anchoring (see `graph_perf`).
//! - Rendering: quadtree viewport culling + LOD selection (full cards / simple cards / batch canvas
//!   rectangles / spatial cluster supernodes). Pan/zoom only builds O(visible) GPUI elements.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::{
    canvas, div, point, prelude::*, px, quad, size, AnyElement, BorderStyle, Bounds, Context,
    Corners, Edges, FontWeight, Hsla, MouseButton, Pixels, SharedString,
};

use crate::icons::icon;
use crate::mock::{AgentRole, AgentSessionData, AgentStatus};
use crate::state::{PaneType, PrimeAgentApp, TileNode};
use crate::theme::ThemePalette;

use crate::components::graph_perf;

use graph_perf::{
    choose_lod, compute_clusters, LayoutCache, RectF, RenderLod, DEFAULT_COL_GAP, DEFAULT_NODE_W,
    DEFAULT_NODE_H, DEFAULT_ROW_GAP,
};

#[allow(dead_code)]
pub const NODE_W: f32 = DEFAULT_NODE_W;
#[allow(dead_code)]
pub const NODE_H: f32 = DEFAULT_NODE_H;
#[allow(dead_code)]
pub const COL_GAP: f32 = 260.0;
#[allow(dead_code)]
pub const ROW_GAP: f32 = 108.0;
/// Allow zooming far enough out to see large topologies as cluster supernodes.
pub const MIN_ZOOM: f32 = 0.04;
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
    signature: String,
    layout_fingerprint: u64,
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
            signature: String::new(),
            layout_fingerprint: 0,
        }
    }
}

thread_local! {
    static VIEW_STATE: RefCell<CanvasViewState> = RefCell::new(CanvasViewState::default());
    static SELECTED_NODE_SESSION: RefCell<Option<String>> = const { RefCell::new(None) };
    static GRAPH_SCOPE: Cell<GraphScope> = const { Cell::new(GraphScope::Workspace) };
}

static LAYOUT_CACHE: OnceLock<LayoutCache> = OnceLock::new();

fn layout_cache() -> &'static LayoutCache {
    LAYOUT_CACHE.get_or_init(LayoutCache::default)
}

fn read_selected() -> Option<String> {
    SELECTED_NODE_SESSION.with(|c| c.borrow().clone())
}

fn write_selected(sel: Option<String>) {
    SELECTED_NODE_SESSION.with(|c| *c.borrow_mut() = sel);
}

fn read_scope() -> GraphScope {
    GRAPH_SCOPE.with(|c| c.get())
}

fn write_scope(scope: GraphScope) {
    GRAPH_SCOPE.with(|c| c.set(scope));
}

fn scope_tag(scope: GraphScope) -> u64 {
    match scope {
        GraphScope::Workspace => 1,
        GraphScope::All => 2,
        GraphScope::Session => 3,
    }
}

fn tooltip_for(
    label: impl Into<String>,
) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    let text = label.into();
    move |window, cx| {
        gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
    }
}


fn sanitize_zoom(zoom: f32) -> f32 {
    if zoom.is_finite() && zoom > 0.0 {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    }
}

fn screen_to_world_point(
    sx: f32,
    sy: f32,
    ox: f32,
    oy: f32,
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
) -> Option<(f32, f32)> {
    if !sx.is_finite() || !sy.is_finite() || !ox.is_finite() || !oy.is_finite() || !pan_x.is_finite() || !pan_y.is_finite() {
        return None;
    }
    let z = if zoom.is_finite() && zoom > 0.0 { zoom } else { return None };
    let wx = (sx - ox - pan_x) / z;
    let wy = (sy - oy - pan_y) / z;
    (wx.is_finite() && wy.is_finite()).then_some((wx, wy))
}

fn world_viewport_rect(pan_x: f32, pan_y: f32, vp_w: f32, vp_h: f32, zoom: f32) -> RectF {
    let z = sanitize_zoom(zoom);
    let px = if pan_x.is_finite() { pan_x } else { 0.0 };
    let py = if pan_y.is_finite() { pan_y } else { 0.0 };
    let w = if vp_w.is_finite() && vp_w > 0.0 { vp_w } else { 1.0 };
    let h = if vp_h.is_finite() && vp_h > 0.0 { vp_h } else { 1.0 };
    let margin_world = (NODE_W + NODE_H) / z;
    RectF {
        x: -px / z - margin_world,
        y: -py / z - margin_world,
        w: w / z + margin_world * 2.0,
        h: h / z + margin_world * 2.0,
    }
}

fn compute_fit(positions: &[(f32, f32)], vw: f32, vh: f32) -> (f32, f32, f32) {
    if positions.is_empty() || !vw.is_finite() || !vh.is_finite() || vw <= 1.0 || vh <= 1.0 {
        return (0.0, 0.0, 1.0);
    }
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    let mut any_finite = false;
    for &(x, y) in positions {
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        any_finite = true;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + NODE_W);
        max_y = max_y.max(y + NODE_H);
    }
    if !any_finite {
        return (0.0, 0.0, 1.0);
    }
    let gw = (max_x - min_x).max(NODE_W);
    let gh = (max_y - min_y).max(NODE_H);
    if !gw.is_finite() || !gh.is_finite() {
        return (0.0, 0.0, 1.0);
    }
    let pad_x = 48.0;
    let pad_top = 64.0;
    let pad_bottom = 64.0;
    let aw = (vw - pad_x * 2.0).max(120.0);
    let ah = (vh - pad_top - pad_bottom).max(120.0);
    let raw_zoom = (aw / gw).min(ah / gh);
    let zoom = if raw_zoom.is_finite() { raw_zoom.clamp(MIN_ZOOM, 1.2) } else { 1.0 };
    let pan_x = (vw - gw * zoom) * 0.5 - min_x * zoom;
    let pan_y = (vh - gh * zoom) * 0.5 - min_y * zoom + (pad_top - pad_bottom) * 0.25;
    if !pan_x.is_finite() || !pan_y.is_finite() {
        return (0.0, 0.0, 1.0);
    }
    (pan_x, pan_y, zoom)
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

fn apply_fit(vs: &mut CanvasViewState) {
    let (px_fit, py_fit, z_fit) = compute_fit(&vs.positions, vs.viewport_w, vs.viewport_h);
    vs.pan_x = px_fit;
    vs.pan_y = py_fit;
    vs.zoom = z_fit;
}

/// Zoom keeping `(anchor_x, anchor_y)` (viewport-local pixel coordinates) stationary.
fn zoom_around(vs: &mut CanvasViewState, new_zoom: f32, anchor_x: f32, anchor_y: f32) {
    if !new_zoom.is_finite() || !anchor_x.is_finite() || !anchor_y.is_finite() {
        return;
    }
    let z0 = sanitize_zoom(vs.zoom);
    if !vs.pan_x.is_finite() {
        vs.pan_x = 0.0;
    }
    if !vs.pan_y.is_finite() {
        vs.pan_y = 0.0;
    }
    let z1 = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    if (z1 - z0).abs() < 1e-6 {
        vs.zoom = z1;
        return;
    }
    let cx = (anchor_x - vs.pan_x) / z0;
    let cy = (anchor_y - vs.pan_y) / z0;
    let next_pan_x = anchor_x - cx * z1;
    let next_pan_y = anchor_y - cy * z1;
    if next_pan_x.is_finite() && next_pan_y.is_finite() {
        vs.zoom = z1;
        vs.pan_x = next_pan_x;
        vs.pan_y = next_pan_y;
    }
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


fn render_node_card(
    s: &crate::mock::AgentSessionData,
    idx: usize,
    element_key: &str,
    selection_key: &str,
    session_path: &str,
    force_focus: bool,
    x: f32,
    y: f32,
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    _focus_agent_idx: usize,
    selected_idx: Option<usize>,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let is_focus = force_focus || selected_idx == Some(idx);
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
        AgentRole::Child => "cpu",
        AgentRole::Sibling => "sibling",
    };
    let role_badge = match s.role {
        AgentRole::Root => "Root",
        AgentRole::Child => "Child",
        AgentRole::Sibling => "Sibling",
    };
    let card_hover_bg = p.c(&p.bg_hover);
    let card_hover_border = accent.alpha(0.65);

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

    let element_key_owned = element_key.to_string();
    let status_dot_id = SharedString::from(format!("{}-status-dot", element_key_owned));
    let selection_key_click = selection_key.to_string();
    let selection_key_menu = selection_key.to_string();
    let sp_dbl = session_path.to_string();
    let node_dbg_sel = element_key_owned.clone();
    div()
        .id(SharedString::from(node_dbg_sel.clone()))
        .debug_selector(move || node_dbg_sel.clone())
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(w))
        .h(px(h))
        .overflow_hidden()
        .rounded(px(8.0 * zoom))
        .bg(p.c(&p.bg_card))
        .border(px(if is_focus { 1.5 } else { 1.0 } * zoom))
        .border_color(border_col)
        .hover(move |st| st.bg(card_hover_bg).border_color(card_hover_border))
        .px(px(pad_x))
        .py(px(pad_y))
        .flex()
        .flex_col()
        .justify_between()
        .cursor_pointer()
        .tooltip(tooltip_for(format!("{} ({})", node_tip, role_badge)))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, _w, cx| {
            cx.stop_propagation();
            // Do not hijack main conversation pane focus on right-click; select node to show actions.
            if idx < this.sessions.len() && this.sidebar_open {
                this.sidebar_menu = Some((format!("agent:{}", idx), f32::from(ev.position.x), f32::from(ev.position.y)));
            }
            write_selected(Some(selection_key_menu.clone()));
            cx.notify();
        }))
        .on_click(cx.listener(move |this, ev: &gpui_kit::ClickEvent, _w, cx| {
            cx.stop_propagation();
            if ev.click_count() >= 2 {
                write_selected(None);
                if idx < this.sessions.len() {
                    this.open_session_in_main_pane(idx, cx);
                } else if !sp_dbl.is_empty() {
                    open_session_path_in(this, &sp_dbl, false, cx);
                }
                cx.notify();
            } else {
                write_selected(Some(selection_key_click.clone()));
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
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(name_fs))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(text_primary)
                        .child(s.name.clone()),
                )
                .child(
                    div()
                        .id(status_dot_id)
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
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px((4.0 * zoom).max(2.0)))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(meta_fs))
                        .text_color(text_muted)
                        .child(model_short),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px((3.5 * zoom).max(2.0)))
                        .rounded(px((3.0 * zoom).max(1.5)))
                        .bg(p.c(&p.border_subtle).alpha(0.45))
                        .text_size(px((8.5 * zoom).max(6.5)))
                        .text_color(text_muted)
                        .child(role_badge),
                ),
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
    element_key: &str,
    session_path: &str,
    vp_w: f32,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let _ = element_key;
    let sp_focus = session_path.to_string();
    let sp_beside = session_path.to_string();
    let is_live = idx != usize::MAX;
    let accent = p.c(&p.accent);
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let hover_bg = p.c(&p.bg_hover);
    let status_dot_col = status_color(p, &s.status);
    let status_text = status_word(&s.status).to_string();
    let ctx_pct = s.ctx_percent.map(|v| v.min(100) as f32 / 100.0);
    let ctx_text = if s.ctx_label.trim().is_empty() {
        match s.ctx_percent {
            Some(v) => format!("{}%", v),
            None => "--%".to_string(),
        }
    } else {
        s.ctx_label.clone()
    };
    let pop_w = if vp_w > 40.0 {
        (vp_w - 24.0).clamp(220.0, 292.0)
    } else {
        292.0
    };

    div()
        .id("agent-graph-detail-popover")
        .debug_selector(|| "agent-graph-detail-popover".to_string())
        .absolute()
        .left(px(12.0))
        .bottom(px(52.0))
        .w(px(pop_w))
        .rounded(px(8.0))
        .bg(p.c(&p.bg_elevated).alpha(0.96))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .shadow_lg()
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
                        .id("ag-pop-status-dot")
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
                        .id("ag-pop-close")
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
                        .id("ag-pop-cwd")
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
                        .when_some(ctx_pct, |d, frac| {
                            d.child(
                                div()
                                    .w(px(76.0 * frac))
                                    .h(px(3.5))
                                    .rounded(px(2.0))
                                    .bg(if frac >= 0.85 { p.c(&p.warning) } else { accent }),
                            )
                        }),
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
                    if idx < this.sessions.len() {
                        this.open_session_in_main_pane(idx, cx);
                    } else if !sp_focus.is_empty() {
                        open_session_path_in(this, &sp_focus, false, cx);
                    }
                }))
                .child(popover_btn("graph-pop-beside", "split-right", "Beside", "Open side by side", false, p, cx, move |this, cx| {
                    write_selected(None);
                    if idx < this.sessions.len() {
                        this.open_agent_beside(idx, cx);
                    } else if !sp_beside.is_empty() {
                        open_session_path_in(this, &sp_beside, true, cx);
                    }
                }))
                .child(if is_live {
                    popover_btn("graph-pop-inspect", "lock", "Inspect", "Lock Inspect to this agent", false, p, cx, move |this, cx| {
                        if idx < this.sessions.len() {
                            lock_inspect_on(this, idx, 0);
                            cx.notify();
                        }
                    })
                } else {
                    div()
                        .id("graph-pop-inspect")
                        .debug_selector(|| "graph-pop-inspect".to_string())
                        .flex_1()
                        .h(px(28.0))
                        .rounded(px(6.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(5.0))
                        .bg(p.c(&p.bg_input).alpha(0.55))
                        .border_1()
                        .border_color(p.c(&p.border_subtle).alpha(0.6))
                        .opacity(0.55)
                        .tooltip(tooltip_for("Open session first to inspect its Python kernel"))
                        .child(icon("lock", 12.0, p.c(&p.text_faint)))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.c(&p.text_faint))
                                .child("Inspect"),
                        )
                        .into_any_element()
                }),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphScope {
    Workspace,
    All,
    Session,
}

impl GraphScope {
    fn label(self) -> &'static str {
        match self {
            GraphScope::Workspace => "Workspace",
            GraphScope::All => "All",
            GraphScope::Session => "Session",
        }
    }
}

#[allow(dead_code)]
fn default_graph_scope() -> GraphScope {
    GraphScope::Workspace
}

/// Normalize a directory path for workspace comparison: backslashes unified,
/// Windows verbatim prefix stripped, trailing slashes removed, lowercase on Windows.
fn normalize_workspace_key(path: &str) -> String {
    path_key_of(path).trim_end_matches('/').to_string()
}

fn is_windows_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'/')
}

fn path_key_of(path: &str) -> String {
    let trimmed = path.trim().replace('\\', "/");
    let stripped = trimmed.strip_prefix("//?/").unwrap_or(&trimmed);
    if cfg!(windows) || is_windows_drive_path(stripped) {
        stripped.to_lowercase()
    } else {
        stripped.to_string()
    }
}

fn workspace_short_name(cwd: &str) -> String {
    let norm = cwd.trim().replace('\\', "/");
    let clean = norm.trim_end_matches('/');
    if clean.len() == 2 && clean.ends_with(':') {
        return clean.to_string();
    }
    clean
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(cwd)
        .to_string()
}

fn parent_dir_of(path: &str) -> String {
    let norm = path.trim().replace('\\', "/");
    let trimmed = norm.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => trimmed[..i].to_string(),
        None => String::new(),
    }
}

fn non_empty_str(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t == "." || t == "..." { None } else { Some(t.to_string()) }
}

/// Pure `session_cwd_for` core taking the cached summary JSON for the session id.
#[allow(dead_code)]
fn session_cwd_for_core(s: &AgentSessionData, cache_item: Option<&serde_json::Value>, session_file: Option<&str>) -> String {
    if let Some(c) = non_empty_str(&s.cwd) {
        return c;
    }
    if let Some(item) = cache_item {
        if let Some(c) = item.get("cwd").and_then(|v| v.as_str()).and_then(non_empty_str) {
            return c;
        }
    }
    let _ = session_file;
    String::new()
}



fn render_simple_node_card(
    node: &GraphNode,
    x: f32,
    y: f32,
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    selected: bool,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let left = pan_x + x * zoom;
    let top = pan_y + y * zoom;
    let w = NODE_W * zoom;
    let h = NODE_H * zoom;
    let border_col = if selected { p.c(&p.accent) } else { p.c(&p.border_subtle) };
    let dot_col = status_color(p, &node.card.status);
    let name = node.card.name.chars().take(20).collect::<String>();
    let element_id = node.element_id.clone();
    let sel_key = node.key.clone();
    let idx = node.slot_idx.unwrap_or(usize::MAX);
    let sp = node.session_path.clone();
    div()
        .id(SharedString::from(element_id.clone()))
        .debug_selector(move || element_id.clone())
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(w.max(4.0)))
        .h(px(h.max(4.0)))
        .rounded(px(6.0 * zoom))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(border_col)
        .cursor_pointer()
        .flex()
        .flex_col()
        .justify_center()
        .items_center()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, ev: &gpui_kit::ClickEvent, _w, cx| {
            cx.stop_propagation();
            if ev.click_count() >= 2 {
                write_selected(None);
                if idx < this.sessions.len() {
                    this.open_session_in_main_pane(idx, cx);
                } else {
                    open_session_path_in(this, &sp, false, cx);
                }
            } else {
                write_selected(Some(sel_key.clone()));
                cx.notify();
            }
        }))
        .child(
            div()
                .w(px((8.0 * zoom).max(4.0)))
                .h(px((8.0 * zoom).max(4.0)))
                .rounded_full()
                .bg(dot_col),
        )
        .child(
            div()
                .px(px(2.0))
                .truncate()
                .text_size(px((10.0 * zoom).max(8.0)))
                .text_color(p.c(&p.text_secondary))
                .child(name),
        )
        .into_any_element()
}


#[derive(Clone, Debug)]
struct RawSummaryRecord {
    item: serde_json::Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InventoryTarget {
    Workspace,
    All,
}

struct InventoryCache {
    records: Vec<RawSummaryRecord>,
    /// Hash fingerprint of fetched record identities so unchanged polls never trigger UI rebuilds.
    data_hash: u64,
    last_fetch: Option<std::time::Instant>,
    fetching: bool,
    target: InventoryTarget,
}

fn inventory_cache() -> &'static Mutex<InventoryCache> {
    static CACHE: OnceLock<Mutex<InventoryCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(InventoryCache {
            records: Vec::new(),
            data_hash: 0,
            last_fetch: None,
            fetching: false,
            target: InventoryTarget::Workspace,
        })
    })
}

struct InventoryBatch {
    target: InventoryTarget,
    records: Vec<RawSummaryRecord>,
}

fn inventory_channel() -> &'static (std::sync::mpsc::Sender<InventoryBatch>, Mutex<std::sync::mpsc::Receiver<InventoryBatch>>) {
    static CH: OnceLock<(std::sync::mpsc::Sender<InventoryBatch>, Mutex<std::sync::mpsc::Receiver<InventoryBatch>>)> = OnceLock::new();
    CH.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<InventoryBatch>();
        (tx, Mutex::new(rx))
    })
}

/// Hash summary records with a fast non-cryptographic hash over identity fields and status/cwd.
/// Avoids formatting or cloning JSON on the main thread during unchanged polls.
fn summary_records_fingerprint(records: &[RawSummaryRecord]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for r in records {
        let sid = json_str(&r.item, &["activeSessionId"]);
        let psid = json_str(&r.item, &["sessionId", "id"]);
        let file = json_str(&r.item, &["sessionFile", "sessionPath", "path"]);
        let status = json_str(&r.item, &["status"]);
        let updated = r.item.get("updatedAt").map(|v| v.to_string()).unwrap_or_default();
        for s in [sid.as_str(), psid.as_str(), file.as_str(), status.as_str(), updated.as_str()] {
            h ^= s.len() as u64;
            for &b in s.as_bytes() {
                h = (h ^ b as u64).wrapping_mul(0x100000001b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0x9e3779b97f4a7c15;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn drain_inventory_channel() -> bool {
    let (_tx, rx) = inventory_channel();
    let mut changed = false;
    if let Ok(rx_guard) = rx.lock() {
        let mut latest: Option<InventoryBatch> = None;
        while let Ok(batch) = rx_guard.try_recv() {
            latest = Some(batch);
        }
        drop(rx_guard);
        if let Some(batch) = latest {
            if let Ok(mut g) = inventory_cache().lock() {
                let h = summary_records_fingerprint(&batch.records);
                g.fetching = false;
                g.last_fetch = Some(std::time::Instant::now());
                // Only swap records and request redraw when the payload actually changed.
                if h != g.data_hash || g.target != batch.target {
                    g.data_hash = h;
                    g.records = batch.records;
                    g.target = batch.target;
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Request inventory from ONLY the current desktop daemon connection.
/// Never calls `daemons.list` to enumerate host CLI pipes or worker sockets, and never passes
/// `daemonSocket` pointing at foreign sockets (which makes the TS hub open extra `DaemonClient`s).
fn request_graph_inventory(app: &PrimeAgentApp, target: InventoryTarget, force: bool) {
    let Some(client) = app.bridge.as_ref().and_then(|b| b.get_client()) else { return };
    {
        let mut g = match inventory_cache().lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if g.fetching {
            return;
        }
        let min_interval = match target {
            // Workspace uses local slots immediately and only needs occasional saved refresh.
            InventoryTarget::Workspace => std::time::Duration::from_secs(20),
            InventoryTarget::All => std::time::Duration::from_secs(12),
        };
        if !force {
            if let Some(t) = g.last_fetch {
                if t.elapsed() < min_interval && g.target == target {
                    return;
                }
            }
        }
        g.fetching = true;
        g.target = target;
        g.last_fetch = Some(std::time::Instant::now());
    }

    let tx = inventory_channel().0.clone();
    let focus_cwd = app
        .sessions
        .get(app.focus_agent_idx.min(app.sessions.len().saturating_sub(1)))
        .map(|s| s.cwd.clone())
        .filter(|c| !c.trim().is_empty())
        .or_else(|| {
            app.bridge.as_ref().and_then(|b| {
                b.initial_state_cache.lock().ok().and_then(|s| {
                    s.as_ref().and_then(|v| v.get("cwd")).and_then(|x| x.as_str()).map(str::to_string)
                })
            })
        })
        .unwrap_or_default();

    std::thread::Builder::new()
        .name("pa-graph-inventory".into())
        .spawn(move || {
            let mut merged: Vec<RawSummaryRecord> = Vec::new();
            // O(1) dedup indexes instead of O(N^2) linear `merged.iter_mut().find(...)` with path_key_of.
            let mut file_to_idx: HashMap<String, usize> = HashMap::new();
            let mut psid_to_idx: HashMap<String, usize> = HashMap::new();
            let mut asid_to_idx: HashMap<String, usize> = HashMap::new();

            let mut push_item = |item: &serde_json::Value, is_live: bool| {
                let sid = json_str(item, &["activeSessionId"]);
                let psid = json_str(item, &["sessionId", "id"]);
                let file = json_str(item, &["sessionFile", "sessionPath", "path"]);
                let msg_count = item.get("messageCount").and_then(|v| v.as_u64()).unwrap_or(0);
                let is_active_flag = item.get("isActive").and_then(|v| v.as_bool()).unwrap_or(false)
                    || item.get("isSessionActive").and_then(|v| v.as_bool()).unwrap_or(false)
                    || !sid.is_empty();
                let lifecycle = json_str(item, &["lifecycle"]);
                let has_parent = !json_str(item, &["parentSessionPath", "parentSessionId", "parentActiveSessionId"]).is_empty()
                    || item.get("rlmDepth").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
                if !is_active_flag && !has_parent && msg_count == 0 {
                    return;
                }
                if lifecycle == "draft" && !is_active_flag && msg_count == 0 && !has_parent {
                    return;
                }
                let fkey = if file.is_empty() { String::new() } else { path_key_of(&file) };
                let existing = if !fkey.is_empty() { file_to_idx.get(&fkey).copied() } else { None }
                    .or_else(|| if !psid.is_empty() { psid_to_idx.get(&psid).copied() } else { None })
                    .or_else(|| if !sid.is_empty() { asid_to_idx.get(&sid).copied() } else { None });

                if let Some(slot_idx) = existing {
                    if let Some(obj) = merged[slot_idx].item.as_object_mut() {
                        for (k, v) in item.as_object().into_iter().flatten() {
                            if is_live || !obj.contains_key(k) {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                        if is_live {
                            obj.insert("isActive".to_string(), serde_json::Value::Bool(true));
                        }
                    }
                } else {
                    let mut it = item.clone();
                    if is_live {
                        if let Some(o) = it.as_object_mut() {
                            o.insert("isActive".to_string(), serde_json::Value::Bool(true));
                        }
                    }
                    let new_idx = merged.len();
                    if !fkey.is_empty() {
                        file_to_idx.insert(fkey, new_idx);
                    }
                    if !psid.is_empty() {
                        psid_to_idx.insert(psid, new_idx);
                    }
                    if !sid.is_empty() {
                        asid_to_idx.insert(sid, new_idx);
                    }
                    merged.push(RawSummaryRecord { item: it });
                }
            };

            // Both `sessions.list` and `sessions.saved` run WITHOUT daemonSocket so the TS hub uses
            // `ensureClient()` on the current desktop daemon rather than opening new sockets.
            if let Ok(res) = client.call_blocking("sessions.list", serde_json::json!({}), std::time::Duration::from_secs(6)) {
                if let Some(arr) = res.get("sessions").and_then(|v| v.as_array()) {
                    for it in arr {
                        push_item(it, true);
                    }
                }
            }
            if let Ok(res) = client.call_blocking(
                "sessions.saved",
                serde_json::json!({ "scope": "all" }),
                std::time::Duration::from_secs(10),
            ) {
                if let Some(arr) = res.get("sessions").or_else(|| res.as_array().map(|_| &res)).and_then(|v| v.as_array()) {
                    for it in arr {
                        push_item(it, false);
                    }
                }
            }

            // Workspace scope filters on the background thread by workspace cwd, avoiding shipping
            // thousands of foreign-cwd saved sessions onto the main thread.
            if target == InventoryTarget::Workspace && !focus_cwd.trim().is_empty() {
                let ws_key = normalize_workspace_key(&focus_cwd);
                let parent_dir_key = normalize_workspace_key(&parent_dir_of(&focus_cwd));
                merged.retain(|r| {
                    let cwd = json_str(&r.item, &["cwd"]);
                    if cwd.is_empty() {
                        return true;
                    }
                    let k = normalize_workspace_key(&cwd);
                    k == ws_key || k == parent_dir_key
                });
            }
            let _ = tx.send(InventoryBatch { target, records: merged });
        })
        .ok();
}

/// Background poller: ONLY notifies the window when inventory data actually changed, and stops
/// polling while the Graph pane is not mounted (a thread-local `GRAPH_VISIBLE` flag is set by
/// render; also checks that the current entity still exists).
fn ensure_inventory_poller(cx: &mut Context<PrimeAgentApp>) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.get().is_some() {
        return;
    }
    let _ = STARTED.set(());
    let weak = cx.entity().downgrade();
    cx.spawn(async move |_this, async_cx: &mut gpui_kit::AsyncApp| {
        loop {
            async_cx
                .background_executor()
                .timer(std::time::Duration::from_millis(2000))
                .await;
            let changed = drain_inventory_channel();
            let recent_graph = GRAPH_LAST_RENDER_MS.with(|c| {
                let now = crate::ui_orchestrator::now_ms();
                c.get() > 0 && now.saturating_sub(c.get()) < 8000
            });
            let alive = weak
                .update(async_cx, |app, cx| {
                    if !recent_graph {
                        return;
                    }
                    let connected = app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);
                    if connected {
                        let target = match read_scope() {
                            GraphScope::All => InventoryTarget::All,
                            _ => InventoryTarget::Workspace,
                        };
                        request_graph_inventory(app, target, false);
                    }
                    if changed {
                        cx.notify();
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        }
    })
    .detach();
}


thread_local! {
    static GRAPH_LAST_RENDER_MS: Cell<u64> = const { Cell::new(0) };
}

fn session_cwd_for(app: &PrimeAgentApp, idx: usize) -> String {
    let s = match app.sessions.get(idx) {
        Some(s) => s,
        None => return String::new(),
    };
    if let Some(c) = non_empty_str(&s.cwd) {
        return c;
    }
    let mut owned_item = None;
    if let Some(ctrl) = app.bridge.as_ref() {
        let sid_opt = app.session_id_for_agent(idx);
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            if let Some(sid) = sid_opt.as_deref() {
                if let Some(v) = cache.get(sid) {
                    owned_item = Some(v.clone());
                }
            }
            if owned_item.is_none() {
                for (k, v) in cache.iter() {
                    if app.session_id_to_index.get(k.as_str()) == Some(&idx) {
                        owned_item = Some(v.clone());
                        break;
                    }
                }
            }
        }
    }
    if let Some(c) = owned_item
        .as_ref()
        .and_then(|item| item.get("cwd"))
        .and_then(|v| v.as_str())
        .and_then(non_empty_str)
    {
        return c;
    }
    if idx == app.focus_agent_idx || app.session_id_for_agent(idx).as_ref() == app.active_session_id.as_ref() {
        if let Some(ctrl) = app.bridge.as_ref() {
            if let Ok(snap) = ctrl.initial_state_cache.lock() {
                if let Some(c) = snap.as_ref().and_then(|v| v.get("cwd")).and_then(|v| v.as_str()).and_then(non_empty_str) {
                    return c;
                }
            }
        }
    }
    session_file_for_slot(app, idx).as_deref().map(parent_dir_of).unwrap_or_default()
}

fn session_file_for_slot(app: &PrimeAgentApp, idx: usize) -> Option<String> {
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Some(sid) = app.session_id_for_agent(idx) {
            if let Some(f) = ctrl.session_file_for_id(&sid).filter(|s| !s.is_empty()) {
                return Some(f);
            }
        }
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for (k, v) in cache.iter() {
                if app.session_id_to_index.get(k.as_str()) == Some(&idx) {
                    if let Some(f) = v
                        .get("sessionFile")
                        .or_else(|| v.get("sessionPath"))
                        .or_else(|| v.get("path"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        return Some(f.to_string());
                    }
                }
            }
        }
    }
    app.session_id_to_index
        .iter()
        .filter(|(_, &i)| i == idx)
        .map(|(k, _)| k.as_str())
        .find(|k| k.to_lowercase().ends_with(".jsonl"))
        .map(|k| k.to_string())
}

fn cached_value_for_slot(app: &PrimeAgentApp, idx: usize) -> Option<serde_json::Value> {
    let ctrl = app.bridge.as_ref()?;
    let sid_opt = app.session_id_for_agent(idx);
    let cache = ctrl.session_list_cache.lock().ok()?;
    if let Some(sid) = sid_opt.as_deref() {
        if let Some(v) = cache.get(sid) {
            return Some(v.clone());
        }
    }
    for (k, v) in cache.iter() {
        if app.session_id_to_index.get(k.as_str()) == Some(&idx) {
            return Some(v.clone());
        }
    }
    None
}

fn session_file_for_cache_item(app: &PrimeAgentApp, idx: usize) -> Option<String> {
    session_file_for_slot(app, idx).or_else(|| {
        cached_value_for_slot(app, idx).and_then(|v| {
            v.get("sessionFile")
                .or_else(|| v.get("sessionPath"))
                .or_else(|| v.get("path"))
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
        })
    })
}

#[derive(Clone, Debug)]
struct GraphNode {
    key: String,
    key_hash: u64,
    element_id: String,
    slot_idx: Option<usize>,
    session_path: String,
    active_id: String,
    session_id: String,
    parent_refs: Vec<String>,
    card: AgentSessionData,
}

impl GraphNode {
    fn with_hash(mut self) -> Self {
        self.key_hash = graph_perf::key_hash_of(&self.key);
        self
    }

    /// Insert identity tokens into `map` without re-allocating for already-interned tokens.
    fn index_tokens(&self, map: &mut HashMap<String, usize>, idx: usize) {
        if !self.active_id.is_empty() {
            map.entry(format!("id:{}", self.active_id)).or_insert(idx);
        }
        if !self.session_id.is_empty() {
            map.entry(format!("id:{}", self.session_id)).or_insert(idx);
        }
        if !self.session_path.is_empty() {
            map.entry(format!("path:{}", path_key_of(&self.session_path))).or_insert(idx);
        }
    }

    fn matches_tokens(&self, map: &HashMap<String, usize>) -> Option<usize> {
        if !self.active_id.is_empty() {
            if let Some(&i) = map.get(&format!("id:{}", self.active_id)) {
                return Some(i);
            }
        }
        if !self.session_id.is_empty() {
            if let Some(&i) = map.get(&format!("id:{}", self.session_id)) {
                return Some(i);
            }
        }
        if !self.session_path.is_empty() {
            if let Some(&i) = map.get(&format!("path:{}", path_key_of(&self.session_path))) {
                return Some(i);
            }
        }
        None
    }
}

fn stable_hash_hex(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

fn json_str(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            return s.to_string();
        }
    }
    String::new()
}

fn card_from_summary(item: &serde_json::Value, fallback_model: &str) -> AgentSessionData {
    let mut c = AgentSessionData::new_pending("Session", &json_str(item, &["cwd"]));
    c.model = json_str(item, &["model", "modelId"]).trim().to_string();
    if c.model.is_empty() || c.model == "..." {
        c.model = fallback_model.to_string();
    }
    let status = json_str(item, &["status", "lifecycle"]);
    c.status = match status.as_str() {
        "running" | "working" | "streaming" => AgentStatus::Running,
        "idle" => AgentStatus::Idle,
        _ => {
            if item.get("isActive").and_then(|v| v.as_bool()).unwrap_or(false) {
                AgentStatus::Idle
            } else {
                AgentStatus::Inactive
            }
        }
    };
    if let Some(pct) = item.get("contextPercent").or_else(|| item.get("ctxPercent")).and_then(|v| v.as_f64()) {
        c.set_context_percent(Some(pct.clamp(0.0, 100.0)));
    }
    let name = item
        .get("name")
        .or_else(|| item.get("sessionName"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("(no messages)"))
        .map(|s| s.to_string());
    if let Some(n) = name {
        c.name = n;
    } else if c.name == "Session" {
        let first = item.get("firstMessage").or_else(|| item.get("summary")).and_then(|v| v.as_str()).unwrap_or("");
        let cleaned: String = first.split_whitespace().collect::<Vec<_>>().join(" ");
        if !cleaned.is_empty() {
            c.name = cleaned.chars().take(48).collect();
        } else {
            let p = json_str(item, &["sessionFile", "sessionPath", "path"]);
            if !p.is_empty() {
                let stem = p.rsplit(['/', '\\']).next().unwrap_or("").trim_end_matches(".jsonl");
                if !stem.is_empty() {
                    c.name = stem.chars().take(24).collect();
                }
            }
        }
    }
    c
}

fn node_from_summary(item: &serde_json::Value, fallback_model: &str, prefix: &str) -> GraphNode {
    let path = json_str(item, &["sessionFile", "sessionPath", "path"]);
    let psid = json_str(item, &["sessionId", "id"]);
    let asid = json_str(item, &["activeSessionId"]);
    let mut parent_refs = Vec::new();
    for k in ["parentActiveSessionId", "parentSessionId", "parentSessionPath"] {
        let val = json_str(item, &[k]);
        if !val.is_empty() {
            parent_refs.push(val);
        }
    }
    let identity = if !psid.is_empty() {
        psid.clone()
    } else if !path.is_empty() {
        path_key_of(&path)
    } else {
        asid.clone()
    };
    let identity = if identity.is_empty() {
        stable_hash_hex(&item.to_string())
    } else {
        identity
    };
    let key = format!("{}:{}", prefix, identity);
    let element_id = format!("agent-graph-node-ext-{}", stable_hash_hex(&key));
    GraphNode {
        key_hash: graph_perf::key_hash_of(&key),
        key,
        element_id,
        slot_idx: None,
        session_path: path,
        active_id: asid,
        session_id: psid,
        parent_refs,
        card: card_from_summary(item, fallback_model),
    }
}

struct NodePool {
    nodes: Vec<GraphNode>,
    tokens: HashMap<String, usize>,
}

impl NodePool {
    fn new() -> Self {
        Self { nodes: Vec::new(), tokens: HashMap::new() }
    }

    /// O(1) token lookup dedup; returns pool index (existing or newly inserted).
    fn push_dedup(&mut self, node: GraphNode) -> usize {
        if let Some(existing) = node.matches_tokens(&self.tokens) {
            return existing;
        }
        let idx = self.nodes.len();
        node.index_tokens(&mut self.tokens, idx);
        self.nodes.push(node.with_hash());
        idx
    }
}

/// Pure Session-scope selection over slot parent indices (O(N) via children adjacency + BFS).
fn select_session_tree_indices(parents: &[Option<usize>], anchor: usize) -> Vec<usize> {
    let n = parents.len();
    if n == 0 {
        return Vec::new();
    }
    let start = anchor.min(n - 1);
    let mut root = start;
    let mut seen = vec![false; n];
    seen[root] = true;
    loop {
        match parents.get(root).and_then(|p| *p) {
            Some(p) if p < n && p != root && !seen[p] => {
                seen[p] = true;
                root = p;
            }
            _ => break,
        }
    }
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, p) in parents.iter().enumerate() {
        if let Some(pi) = *p {
            if pi < n && pi != i {
                children[pi].push(i);
            }
        }
    }
    let mut out = Vec::new();
    let mut in_out = vec![false; n];
    let mut frontier = vec![root];
    in_out[root] = true;
    out.push(root);
    while let Some(r) = frontier.pop() {
        for &c in &children[r] {
            if !in_out[c] {
                in_out[c] = true;
                out.push(c);
                frontier.push(c);
            }
        }
    }
    out.sort_unstable();
    out
}

#[allow(dead_code)]
fn normalized_subset_parents(parents_all: &[Option<usize>], subset: &[usize]) -> (Vec<Option<usize>>, Vec<usize>) {
    let mut local_of: HashMap<usize, usize> = HashMap::with_capacity(subset.len());
    for (i, &orig) in subset.iter().enumerate() {
        local_of.insert(orig, i);
    }
    let mut local_parents: Vec<Option<usize>> = subset
        .iter()
        .map(|&orig| {
            let p = parents_all.get(orig).copied().flatten()?;
            if p == orig { return None; }
            local_of.get(&p).copied()
        })
        .collect();
    for i in 0..local_parents.len() {
        let mut seen = HashSet::new();
        let mut cur = i;
        while let Some(p) = local_parents[cur] {
            if !seen.insert(p) || p == i {
                local_parents[i] = None;
                break;
            }
            cur = p;
        }
    }
    let orig_mapped: Vec<Option<usize>> = local_parents.iter().map(|p| p.map(|lp| subset[lp])).collect();
    (orig_mapped, subset.to_vec())
}

fn workspace_scope_indices(
    slot_cwds: &[String],
    slot_parent_idxs: &[Option<usize>],
    slot_sessions: &[AgentSessionData],
    focus_idx: usize,
    workspace_key_override: Option<&str>,
) -> (Vec<usize>, String, String) {
    let n = slot_cwds.len().min(slot_sessions.len());
    let focus = if n == 0 { 0 } else { focus_idx.min(n - 1) };
    let mut ws_key = workspace_key_override
        .map(normalize_workspace_key)
        .unwrap_or_else(|| normalize_workspace_key(&slot_cwds.get(focus).cloned().unwrap_or_default()));
    if ws_key.is_empty() {
        if let Some(f) = slot_cwds.iter().find(|c| !c.trim().is_empty()) {
            ws_key = normalize_workspace_key(f);
        }
    }
    let mut out: Vec<usize> = if ws_key.is_empty() {
        (0..n)
            .filter(|&i| slot_sessions[i].status != AgentStatus::Inactive || slot_parent_idxs.get(i).and_then(|p| *p).is_some())
            .collect()
    } else {
        // Single-pass lowercase/normalization per slot cwd (O(N) calls, not O(N^2)).
        let keys: Vec<String> = slot_cwds.iter().map(|c| normalize_workspace_key(c)).collect();
        (0..n).filter(|&i| keys[i] == ws_key).collect()
    };
    if out.is_empty() {
        out = (0..n)
            .filter(|&i| slot_sessions[i].status != AgentStatus::Inactive || slot_parent_idxs.get(i).and_then(|p| *p).is_some())
            .collect();
        if out.is_empty() && n > 0 {
            out.push(focus);
        }
        ws_key.clear();
    }
    out.sort_unstable();
    out.dedup();
    let cwd_display = if ws_key.is_empty() {
        String::new()
    } else {
        slot_cwds
            .iter()
            .find(|c| normalize_workspace_key(c) == ws_key)
            .cloned()
            .unwrap_or_else(|| ws_key.clone())
    };
    let label = if ws_key.is_empty() {
        "All active sessions".to_string()
    } else {
        workspace_short_name(&cwd_display)
    };
    (out, label, cwd_display)
}

/// Resolve parent indices for nodes using precomputed hash maps and a linear O(N) cycle-break
/// (parent pointers form a functional graph with out-degree <= 1, so walking each chain with a
/// `visiting` mark visits each node at most twice across the whole graph: O(N) total, no per-node HashSet!).
fn resolve_parents_for_nodes(nodes: &[GraphNode], slot_parents: &[Option<usize>]) -> Vec<Option<usize>> {
    let n = nodes.len();
    let slot_orig_pos: HashMap<usize, usize> = nodes
        .iter()
        .enumerate()
        .filter_map(|(i, node)| node.slot_idx.map(|si| (si, i)))
        .collect();
    let mut by_token: HashMap<String, usize> = HashMap::with_capacity(n * 3);
    for (i, node) in nodes.iter().enumerate() {
        if !node.active_id.is_empty() {
            by_token.entry(format!("id:{}", node.active_id)).or_insert(i);
        }
        if !node.session_id.is_empty() {
            by_token.entry(format!("id:{}", node.session_id)).or_insert(i);
        }
        if !node.session_path.is_empty() {
            by_token.entry(format!("path:{}", path_key_of(&node.session_path))).or_insert(i);
        }
    }
    let mut eff: Vec<Option<usize>> = vec![None; n];
    for (i, node) in nodes.iter().enumerate() {
        let mut pf = None;
        if let Some(si) = node.slot_idx {
            if let Some(op) = slot_parents.get(si).copied().flatten() {
                if op != si {
                    if let Some(&ni) = slot_orig_pos.get(&op) {
                        pf = Some(ni);
                    }
                }
            }
        }
        if pf.is_none() {
            for r in &node.parent_refs {
                let is_path = r.ends_with(".jsonl") || r.contains('\\') || r.contains('/');
                let tok = if is_path {
                    format!("path:{}", path_key_of(r))
                } else {
                    format!("id:{}", r)
                };
                if let Some(&ni) = by_token.get(&tok) {
                    if ni != i {
                        pf = Some(ni);
                        break;
                    }
                }
            }
        }
        eff[i] = pf;
    }
    break_parent_cycles(&mut eff);
    eff
}

/// O(N) cycle-breaking for functional parent links (`state`: 0=unvisited, 1=in current chain, 2=done).
fn break_parent_cycles(parents: &mut [Option<usize>]) {
    let n = parents.len();
    let mut state = vec![0u8; n];
    for start in 0..n {
        if state[start] != 0 {
            continue;
        }
        let mut cur = start;
        let mut path = Vec::new();
        loop {
            state[cur] = 1;
            path.push(cur);
            match parents[cur] {
                Some(p) if p < n => {
                    if state[p] == 1 {
                        // Found a cycle: cut the link at `p` (the first cycle member in this chain).
                        parents[p] = None;
                        break;
                    } else if state[p] == 2 {
                        break;
                    }
                    cur = p;
                }
                _ => break,
            }
        }
        for node in path {
            state[node] = 2;
        }
    }
}

/// Pure merge + deduplication + parent resolution + scoped layout used by render and benchmarks.
/// Returns `(positions, edges, layout_arc)`. Cached by `layout_cache()` via key fingerprints.
fn merge_and_layout(
    app: &PrimeAgentApp,
    agent_idx: usize,
    scope: GraphScope,
) -> (Vec<GraphNode>, Vec<Option<usize>>, Arc<graph_perf::CachedLayout>, String, String, usize) {
    let n = app.sessions.len();
    let focus_slot = if n == 0 { 0 } else { app.focus_agent_idx.min(n - 1) };
    let anchor_slot = if agent_idx < n { agent_idx } else { focus_slot };
    let slot_parents: Vec<Option<usize>> = app.sessions.iter().map(|s| s.parent_idx).collect();

    let mut slot_nodes: Vec<GraphNode> = Vec::with_capacity(n);
    for (i, s) in app.sessions.iter().enumerate() {
        // Only consult expensive cache lookups when there are non-slot inventory records or cache entries
        // that might supply parent refs. Cache lookup itself is O(1) by activeSessionId first.
        let cv = cached_value_for_slot(app, i);
        let sid = {
            let from_cache = cv.as_ref().map(|v| json_str(v, &["activeSessionId"])).unwrap_or_default();
            if !from_cache.is_empty() { from_cache } else { app.session_id_for_agent(i).unwrap_or_default() }
        };
        let psid = {
            let from_cache = cv.as_ref().map(|v| json_str(v, &["sessionId"])).unwrap_or_default();
            if !from_cache.is_empty() {
                from_cache
            } else if let Some(ctrl) = app.bridge.as_ref() {
                ctrl.persistent_session_id_for(i).unwrap_or_default()
            } else {
                String::new()
            }
        };
        let path = session_file_for_cache_item(app, i).unwrap_or_default();
        let mut parent_refs = Vec::new();
        if let Some(v) = cv.as_ref() {
            for k in ["parentActiveSessionId", "parentSessionId", "parentSessionPath"] {
                let val = json_str(v, &[k]);
                if !val.is_empty() {
                    parent_refs.push(val);
                }
            }
        }
        let key = format!("slot:{}:{}", i, if sid.is_empty() { psid.clone() } else { sid.clone() });
        slot_nodes.push(GraphNode {
            key_hash: graph_perf::key_hash_of(&key),
            key,
            element_id: format!("agent-graph-node-{}", i),
            slot_idx: Some(i),
            session_path: path,
            active_id: sid,
            session_id: psid,
            parent_refs,
            card: s.clone(),
        });
    }

    match scope {
        GraphScope::Session => {
            let picked = select_session_tree_indices(&slot_parents, anchor_slot);
            let nodes: Vec<GraphNode> = picked.iter().map(|&i| slot_nodes[i].clone()).collect();
            let parents: Vec<Option<usize>> = picked
                .iter()
                .map(|&orig| slot_parents[orig].and_then(|p| picked.binary_search(&p).ok()))
                .collect();
            let lkeys: Vec<String> = nodes.iter().map(|n| n.key.clone()).collect();
            let (arc, _, _) = layout_cache().get_or_compute_prehashed(
                scope_tag(scope), &nodes.iter().map(|n| n.key_hash).collect::<Vec<_>>(), &lkeys, &parents,
                NODE_W, NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
            );
            (nodes, parents, arc, "Session".to_string(), String::new(), anchor_slot)
        }
        GraphScope::Workspace => {
            let focus_cwd = {
                let mut c = session_cwd_for(app, focus_slot);
                if c.trim().is_empty() {
                    if let Some(ctrl) = app.bridge.as_ref() {
                        if let Ok(snap) = ctrl.initial_state_cache.lock() {
                            c = snap.as_ref().and_then(|v| v.get("cwd")).and_then(|x| x.as_str()).unwrap_or("").to_string();
                        }
                    }
                }
                c
            };
            let focus_cwd_key = if focus_cwd.is_empty() { String::new() } else { normalize_workspace_key(&focus_cwd) };

            // Merge slot nodes + cached session summaries + filtered workspace inventory using O(1) token map.
            let mut pool = NodePool::new();
            for sn in slot_nodes.iter() {
                pool.push_dedup(sn.clone());
            }
            if let Some(ctrl) = app.bridge.as_ref() {
                if let Ok(cache) = ctrl.session_list_cache.lock() {
                    for (k, v) in cache.iter() {
                        let node = node_from_summary(v, &app.model_name, &format!("cache:{}", k));
                        pool.push_dedup(node);
                    }
                }
            }
            if let Ok(g) = inventory_cache().lock() {
                // Inventory is already workspace-filtered in the background fetch for Workspace target;
                // still guard by cwd to be safe if scope just switched.
                for rec in &g.records {
                    let cwd = json_str(&rec.item, &["cwd"]);
                    if !focus_cwd_key.is_empty() && !cwd.is_empty() && normalize_workspace_key(&cwd) != focus_cwd_key {
                        continue;
                    }
                    let node = node_from_summary(&rec.item, &app.model_name, "inv");
                    pool.push_dedup(node);
                }
            }

            let pool_cwds: Vec<String> = pool.nodes.iter().map(|node| node.card.cwd.clone()).collect();
            let pool_parents_empty: Vec<Option<usize>> = vec![None; pool.nodes.len()];
            // Use precomputed cwd keys directly for fast filtering (no redundant clone of cards).
            let (picked, label, cwd_display) = if focus_cwd_key.is_empty() {
                let ws = workspace_scope_indices(
                    &pool_cwds, &pool_parents_empty,
                    &pool.nodes.iter().map(|node| node.card.clone()).collect::<Vec<_>>(),
                    0, None,
                );
                ws
            } else {
                let mut out: Vec<usize> = pool_cwds
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.is_empty() || normalize_workspace_key(c) == focus_cwd_key)
                    .map(|(i, _)| i)
                    .collect();
                if out.is_empty() && !slot_nodes.is_empty() {
                    out.push(slot_nodes[focus_slot].slot_idx.unwrap_or(0).min(pool.nodes.len().saturating_sub(1)));
                }
                let disp = focus_cwd.clone();
                let lbl = workspace_short_name(&disp);
                (out, lbl, disp)
            };

            let slot_in_pool: HashMap<usize, usize> = pool
                .nodes
                .iter()
                .enumerate()
                .filter_map(|(pi, n)| n.slot_idx.map(|si| (si, pi)))
                .collect();

            // Build subset indices mapping pool index -> local node index.
            let mut pool_to_local: Vec<Option<usize>> = vec![None; pool.nodes.len()];
            let mut nodes: Vec<GraphNode> = Vec::with_capacity(picked.len());
            for (li, &pi) in picked.iter().enumerate() {
                pool_to_local[pi] = Some(li);
                nodes.push(pool.nodes[pi].clone());
            }
            if nodes.is_empty() && !slot_nodes.is_empty() {
                nodes.push(slot_nodes[focus_slot].clone());
            }

            // Resolve parents directly in subset index space (O(N)).
            let mut by_token: HashMap<String, usize> = HashMap::with_capacity(nodes.len() * 3);
            for (li, node) in nodes.iter().enumerate() {
                node.index_tokens(&mut by_token, li);
            }
            let mut parents: Vec<Option<usize>> = vec![None; nodes.len()];
            for (li, node) in nodes.iter().enumerate() {
                let mut pf = None;
                if let Some(si) = node.slot_idx {
                    if let Some(op) = slot_parents.get(si).copied().flatten() {
                        if op != si {
                            if let Some(&pool_pi) = slot_in_pool.get(&op) {
                                if let Some(lop) = pool_to_local.get(pool_pi).copied().flatten() {
                                    pf = Some(lop);
                                }
                            }
                        }
                    }
                }
                if pf.is_none() {
                    for r in &node.parent_refs {
                        let is_path = r.ends_with(".jsonl") || r.contains('\\') || r.contains('/');
                        let tok = if is_path { format!("path:{}", path_key_of(r)) } else { format!("id:{}", r) };
                        if let Some(&ni) = by_token.get(&tok) {
                            if ni != li {
                                pf = Some(ni);
                                break;
                            }
                        }
                    }
                }
                parents[li] = pf;
            }
            break_parent_cycles(&mut parents);

            for node in &mut nodes {
                if node.element_id.is_empty() {
                    node.element_id = format!("agent-graph-node-ext-{}", stable_hash_hex(&node.key));
                }
            }
            let lkeys: Vec<String> = nodes.iter().map(|n| n.key.clone()).collect();
            let khashes: Vec<u64> = nodes.iter().map(|n| n.key_hash).collect();
            let (arc, _, _) = layout_cache().get_or_compute_prehashed(
                scope_tag(scope), &khashes, &lkeys, &parents, NODE_W, NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
            );
            let focus_local = nodes.iter().position(|node| node.slot_idx == Some(anchor_slot)).unwrap_or(0);
            (nodes, parents, arc, label, cwd_display, focus_local)
        }
        GraphScope::All => {
            let mut pool = NodePool::new();
            for sn in slot_nodes.iter() {
                pool.push_dedup(sn.clone());
            }
            if let Ok(g) = inventory_cache().lock() {
                for rec in &g.records {
                    let node = node_from_summary(&rec.item, &app.model_name, "inv");
                    pool.push_dedup(node);
                }
            }
            if let Some(ctrl) = app.bridge.as_ref() {
                if let Ok(cache) = ctrl.session_list_cache.lock() {
                    for (k, v) in cache.iter() {
                        let node = node_from_summary(v, &app.model_name, &format!("cache:{}", k));
                        pool.push_dedup(node);
                    }
                }
            }
            let nodes: Vec<GraphNode> = pool.nodes;
            let parents = resolve_parents_for_nodes(&nodes, &slot_parents);
            let lkeys: Vec<String> = nodes.iter().map(|n| n.key.clone()).collect();
            let khashes: Vec<u64> = nodes.iter().map(|n| n.key_hash).collect();
            let (arc, _, _) = layout_cache().get_or_compute_prehashed(
                scope_tag(scope), &khashes, &lkeys, &parents, NODE_W, NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
            );
            let focus_local = nodes.iter().position(|node| node.slot_idx == Some(anchor_slot)).unwrap_or(0);
            (nodes, parents, arc, "All".to_string(), String::new(), focus_local)
        }
    }
}

fn open_session_path_in(app: &mut PrimeAgentApp, path: &str, split: bool, cx: &mut Context<PrimeAgentApp>) {
    let path_trim = path.trim().to_string();
    if path_trim.is_empty() {
        return;
    }
    let target_path_key = path_key_of(&path_trim);
    let mut found_slot: Option<usize> = None;
    // Single pass over session_list_cache with O(1) slot lookup by key / activeSessionId.
    if let Some(ctrl) = app.bridge.as_ref() {
        if let Ok(cache) = ctrl.session_list_cache.lock() {
            for (k, v) in cache.iter() {
                let matched = v
                    .get("sessionFile")
                    .or_else(|| v.get("sessionPath"))
                    .or_else(|| v.get("path"))
                    .and_then(|x| x.as_str())
                    .map(|f| path_key_of(f) == target_path_key)
                    .unwrap_or(false);
                if matched {
                    if let Some(asid) = v.get("activeSessionId").and_then(|x| x.as_str()) {
                        found_slot = app.session_id_to_index.get(asid).copied();
                    }
                    if found_slot.is_none() {
                        found_slot = app.session_id_to_index.get(k.as_str()).copied();
                    }
                    break;
                }
            }
        }
    }
    if found_slot.is_none() {
        for i in 0..app.sessions.len() {
            if session_file_for_slot(app, i).map(|p| path_key_of(&p) == target_path_key).unwrap_or(false) {
                found_slot = Some(i);
                break;
            }
        }
    }
    if let Some(idx) = found_slot {
        if split {
            app.open_agent_beside(idx, cx);
        } else {
            app.open_session_in_main_pane(idx, cx);
        }
    }
    if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
        b.send_rpc_tracked(
            "session.open",
            serde_json::json!({ "sessionPath": path_trim, "setPrimary": !split }),
            Some("sidebar.session.open".to_string()),
        );
    }
    app.sidebar_menu = None;
    cx.notify();
}

fn zoom_toolbar_icon_btn(
    id: &'static str,
    icon_name: &'static str,
    tip: &'static str,
    text_muted: Hsla,
    hover_bg: Hsla,
    on_press: impl Fn(&mut CanvasViewState) + 'static,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    div()
        .id(id)
        .w(px(26.0))
        .h(px(24.0))
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |st| st.bg(hover_bg))
        .tooltip(tooltip_for(tip))
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            cx.stop_propagation();
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                on_press(&mut st);
            });
            cx.notify();
        }))
        .child(icon(icon_name, 12.0, text_muted))
        .into_any_element()
}

fn scope_segment_btn(scope: GraphScope, active: bool, p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let sel_id = format!(
        "graph-scope-{}",
        match scope {
            GraphScope::Workspace => "workspace",
            GraphScope::All => "all",
            GraphScope::Session => "session",
        }
    );
    let accent = p.c(&p.accent);
    let text_col = if active { p.c(&p.bg_base) } else { p.c(&p.text_secondary) };
    let bg_col = if active { accent } else { p.c(&p.bg_card) };
    let hover_bg = p.c(&p.bg_hover);
    div()
        .id(SharedString::from(sel_id.clone()))
        .debug_selector(move || sel_id.clone())
        .flex_shrink_0()
        .h(px(24.0))
        .px(px(7.0))
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .bg(bg_col)
        .border_1()
        .border_color(if active { accent } else { p.c(&p.border_subtle) })
        .when(!active, move |d| d.hover(move |st| st.bg(hover_bg)))
        .tooltip(tooltip_for(format!("Show {} graph", scope.label())))
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            cx.stop_propagation();
            if read_scope() != scope {
                write_scope(scope);
                write_selected(None);
                VIEW_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    st.fit_pending = true;
                    st.dragging = false;
                    st.drag_moved = false;
                });
                // Force a fresh background inventory fetch on next render/poll tick.
                if let Ok(mut g) = inventory_cache().lock() {
                    g.last_fetch = None;
                }
                cx.notify();
            }
        }))
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(text_col)
                .child(scope.label().to_string()),
        )
        .into_any_element()
}

struct BatchPaintItem {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    status_c: Hsla,
    focused: bool,
    cluster: bool,
}

fn batch_quad_origin(
    canvas_origin_x: f32,
    canvas_origin_y: f32,
    local_x: f32,
    local_y: f32,
) -> Option<(f32, f32)> {
    if !canvas_origin_x.is_finite()
        || !canvas_origin_y.is_finite()
        || !local_x.is_finite()
        || !local_y.is_finite()
    {
        return None;
    }
    let x = canvas_origin_x + local_x;
    let y = canvas_origin_y + local_y;
    if x.is_finite() && y.is_finite() {
        Some((x, y))
    } else {
        None
    }
}

fn render_batch_nodes_layer(
    items: Vec<BatchPaintItem>,
    card_bg: Hsla,
    border_col: Hsla,
    accent_col: Hsla,
) -> AnyElement {
    canvas(
        move |_, _, _| (),
        move |b: Bounds<Pixels>, _, window: &mut gpui_kit::Window, _cx| {
            let ox = f32::from(b.origin.x);
            let oy = f32::from(b.origin.y);
            if !ox.is_finite() || !oy.is_finite() {
                return;
            }
            for it in &items {
                if !it.w.is_finite() || !it.h.is_finite() {
                    continue;
                }
                let Some((qx, qy)) = batch_quad_origin(ox, oy, it.x, it.y) else {
                    continue;
                };
                let bounds = Bounds {
                    origin: point(px(qx), px(qy)),
                    size: size(px(it.w.max(2.0)), px(it.h.max(2.0))),
                };
                let bcol = if it.focused { accent_col } else { border_col };
                let bw = if it.focused { px(2.0) } else { px(1.0) };
                window.paint_quad(quad(
                    bounds,
                    Corners::all(px((it.w.min(it.h) * 0.12).clamp(1.0, 8.0))),
                    card_bg,
                    Edges::all(bw),
                    bcol,
                    BorderStyle::Solid,
                ));
                if it.cluster {
                    // Draw a subtle inner cluster header band so clusters read as group containers.
                    let band_h = (it.h * 0.25).clamp(3.0, 14.0);
                    if let Some((bx, by)) = batch_quad_origin(ox, oy, it.x + 2.0, it.y + 2.0) {
                        let bb = Bounds {
                            origin: point(px(bx), px(by)),
                            size: size(px((it.w - 4.0).max(2.0)), px(band_h)),
                        };
                        window.paint_quad(quad(
                            bb,
                            Corners::all(px(2.0)),
                            accent_col.alpha(0.25),
                            Edges::all(px(0.0)),
                            accent_col,
                            BorderStyle::Solid,
                        ));
                    }
                    continue;
                }
                let dot = (it.w.min(it.h) * 0.28).clamp(3.0, 9.0);
                let dot_off = (3.0_f32).max(dot * 0.6);
                if let Some((dx, dy)) = batch_quad_origin(ox, oy, it.x + dot_off, it.y + dot_off) {
                    let db = Bounds {
                        origin: point(px(dx), px(dy)),
                        size: size(px(dot), px(dot)),
                    };
                    window.paint_quad(quad(
                        db,
                        Corners::all(px(dot * 0.5)),
                        it.status_c,
                        Edges::all(px(0.0)),
                        it.status_c,
                        BorderStyle::Solid,
                    ));
                }
                if it.w >= 44.0 {
                    let strip_h = ((it.h - dot * 2.0 - 8.0).max(2.0)).min(8.0);
                    if let Some((tx, ty)) = batch_quad_origin(ox, oy, it.x + 4.0, it.y + dot + 7.0) {
                        let tb = Bounds {
                            origin: point(px(tx), px(ty)),
                            size: size(px((it.w - 12.0).max(8.0)), px(strip_h)),
                        };
                        window.paint_quad(quad(
                            tb,
                            Corners::all(px(1.0)),
                            border_col.alpha(0.45),
                            Edges::all(px(0.0)),
                            border_col,
                            BorderStyle::Solid,
                        ));
                    }
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .w_full()
    .h_full()
    .into_any_element()
}


/// Legacy helper retained for tests; delegates to the advanced layered layout engine.
#[allow(dead_code)]
pub fn compute_layout(parents: &[Option<usize>]) -> Vec<(f32, f32)> {
    graph_perf::compute_advanced_layout(
        parents.len(), parents, &[], None, NODE_W, NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
    ).0
}

#[allow(dead_code)]
fn compute_scoped_layout(parents: &[Option<usize>]) -> Vec<(f32, f32)> {
    compute_layout(parents)
}

#[allow(dead_code)]
fn spawn_edges(parents: &[Option<usize>]) -> Vec<(usize, usize)> {
    let (edges, _, _) = graph_perf::build_dag_edges(parents.len(), parents, &[]);
    edges
}


pub fn render_agent_graph_canvas(
    app: &crate::state::PrimeAgentApp,
    agent_idx: usize,
    p: &crate::theme::ThemePalette,
    cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    GRAPH_LAST_RENDER_MS.with(|c| c.set(crate::ui_orchestrator::now_ms()));
    ensure_inventory_poller(cx);
    let scope = read_scope();
    let inv_target = match scope {
        GraphScope::All => InventoryTarget::All,
        _ => InventoryTarget::Workspace,
    };
    // Trigger background fetch without ever blocking the UI thread. Poller (2s) + this trigger
    // ensure inventory arrives even immediately after clicking the Graph tab or switching scope.
    request_graph_inventory(app, inv_target, false);

    let (nodes, _parents, layout_arc, workspace_label, workspace_full_path, _picked_anchor) =
        merge_and_layout(app, agent_idx, scope);

    let positions = &layout_arc.positions;
    let selected_key = read_selected();
    let selected_local: Option<usize> = selected_key
        .as_ref()
        .and_then(|sk| layout_arc.keys.iter().position(|k| k == sk));
    let focus_slot = if app.sessions.is_empty() { 0 } else { app.focus_agent_idx.min(app.sessions.len() - 1) };
    let focus_idx = nodes.iter().position(|n| n.slot_idx == Some(focus_slot)).unwrap_or(0);
    let node_count = nodes.len();

    // Layout / fit state update (short scoped borrow). Auto-fit ONLY when content fingerprint changes.
    let (pan_x, pan_y, zoom) = VIEW_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let sig_changed = st.layout_fingerprint != layout_arc.fingerprint || st.positions.len() != positions.len();
        if sig_changed {
            st.positions = positions.clone();
            st.signature = format!("{}:{}", scope.label(), layout_arc.fingerprint);
            st.layout_fingerprint = layout_arc.fingerprint;
            st.fit_pending = true;
        }
        st.last_session_count = node_count;
        if st.fit_pending {
            apply_fit(&mut st);
            st.fit_pending = st.viewport_measured && st.viewport_w <= 1.0;
        }
        if selected_local.is_none() && selected_key.is_some() {
            write_selected(None);
        }
        (st.pan_x, st.pan_y, st.zoom)
    });

    // Quadtree viewport culling in world coordinates (margin covers one full card so panning is smooth).
    let zoom = sanitize_zoom(zoom);
    let vp_w = VIEW_STATE.with(|c| c.borrow().viewport_w);
    let vp_h = VIEW_STATE.with(|c| c.borrow().viewport_h);
    let world_rect = world_viewport_rect(pan_x, pan_y, vp_w, vp_h, zoom);
    let visible_indices: Vec<usize> = if layout_arc.quadtree.is_empty() {
        (0..node_count).collect()
    } else {
        layout_arc.quadtree.visible_indices(positions, &world_rect, NODE_W, NODE_H)
    };
    let visible_count = visible_indices.len();
    let lod = choose_lod(zoom, visible_count);

    let p_bg = p.c(&p.bg_base);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);
    let border_sub = p.c(&p.border_subtle);

    // Build screen-space edges list only for edges touching the visible node set.
    let visible_flag: Vec<bool> = {
        let mut flags = vec![false; node_count];
        for &vi in &visible_indices {
            if let Some(slot) = flags.get_mut(vi) {
                *slot = true;
            }
        }
        flags
    };
    // World-space viewport bounds for edge culling (edge bbox intersect).
    let edge_world_rect = world_rect;

    let positions_paint = positions.clone();
    let edges_normal: Vec<(usize, usize)> = layout_arc
        .edges
        .iter()
        .copied()
        .filter(|&(par, ch)| {
            if !visible_flag[par] && !visible_flag[ch] {
                return false;
            }
            let (px1, py1) = positions_paint[par];
            let (cx1, cy1) = positions_paint[ch];
            let bx = RectF { x: px1.min(cx1), y: py1.min(cy1), w: (px1 - cx1).abs() + NODE_W, h: (py1 - cy1).abs() + NODE_H };
            bx.intersects(&edge_world_rect)
        })
        .collect();
    let sibling_bridges: Vec<(usize, usize)> = layout_arc
        .sibling_bridges
        .iter()
        .copied()
        .filter(|&(a, b)| visible_flag[a] || visible_flag[b])
        .collect();
    let focus_key_for_paint = selected_local.or(Some(focus_idx));
    let selected_local_for_paint = selected_local;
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

            // Batch all sibling bridges into a SINGLE PathBuilder and paint with 1 draw call.
            if !sibling_bridges.is_empty() {
                let dash_w = (1.0 * vp_zoom).max(0.7);
                let mut pb = gpui_kit::PathBuilder::stroke(px(dash_w))
                    .dash_array(&[px((4.0 * vp_zoom).max(2.0)), px((4.0 * vp_zoom).max(2.0))]);
                for &(a, bidx) in &sibling_bridges {
                    let (ax, ay) = positions_paint[a];
                    let (bx, by) = positions_paint[bidx];
                    let (x1, y1) = screen(ax + NODE_W * 0.5, ay);
                    let (x2, y2) = screen(bx + NODE_W * 0.5, by);
                    let lift = (24.0 * vp_zoom).min(30.0);
                    pb.move_to(point(px(x1), px(y1)));
                    pb.cubic_bezier_to(
                        point(px(x2), px(y2)),
                        point(px(x1 + (x2 - x1) * 0.2), px(y1 - lift)),
                        point(px(x2 - (x2 - x1) * 0.2), px(y2 - lift)),
                    );
                }
                if let Ok(path) = pb.build() {
                    window.paint_path(path, p_edges.c(&p_edges.sibling).alpha(0.55));
                }
            }

            // Batch normal spawn edges into ONE cubic-Bezier path (single draw call), active edges separately.
            let normal_col = p_edges.c(&p_edges.border_strong).alpha(0.75);
            let stroke_w = (1.2 * vp_zoom).max(0.8);
            let mut pb_normal = gpui_kit::PathBuilder::stroke(px(stroke_w));
            let mut pb_active = gpui_kit::PathBuilder::stroke(px((stroke_w * 1.4).max(1.0)));
            let mut any_active = false;
            for &(par, ch) in &edges_normal {
                let (px_c, py_c) = positions_paint[par];
                let (cx_c, cy_c) = positions_paint[ch];
                let (x1, y1) = screen(px_c + NODE_W, py_c + NODE_H * 0.5);
                let (x2, y2) = screen(cx_c, cy_c + NODE_H * 0.5);
                let mx = (x1 + x2) * 0.5;
                let active = focus_key_for_paint == Some(ch)
                    || selected_local_for_paint == Some(par)
                    || selected_local_for_paint == Some(ch);
                let ah = (5.0 * vp_zoom).clamp(2.5, 6.5);
                if active {
                    pb_active.move_to(point(px(x1), px(y1)));
                    pb_active.cubic_bezier_to(
                        point(px(x2), px(y2)),
                        point(px(mx), px(y1)),
                        point(px(mx), px(y2)),
                    );
                    pb_active.move_to(point(px(x2 - ah), px(y2 - ah * 0.6)));
                    pb_active.line_to(point(px(x2), px(y2)));
                    pb_active.line_to(point(px(x2 - ah), px(y2 + ah * 0.6)));
                    any_active = true;
                } else {
                    pb_normal.move_to(point(px(x1), px(y1)));
                    pb_normal.cubic_bezier_to(
                        point(px(x2), px(y2)),
                        point(px(mx), px(y1)),
                        point(px(mx), px(y2)),
                    );
                    pb_normal.move_to(point(px(x2 - ah), px(y2 - ah * 0.6)));
                    pb_normal.line_to(point(px(x2), px(y2)));
                    pb_normal.line_to(point(px(x2 - ah), px(y2 + ah * 0.6)));
                }
            }
            if let Ok(path) = pb_normal.build() {
                window.paint_path(path, normal_col);
            }
            if any_active {
                if let Ok(path) = pb_active.build() {
                    window.paint_path(path, accent.alpha(0.9));
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .w_full()
    .h_full();

    let is_dragging_now = VIEW_STATE.with(|cell| cell.borrow().dragging);
    let mut viewport = div()
        .id(SharedString::from(format!("agent-graph-viewport-{}", agent_idx)))
        .relative()
        .w_full()
        .h_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(p_bg)
        .when(is_dragging_now, |d| d.cursor_grabbing())
        .when(!is_dragging_now, |d| d.cursor_grab())
        .on_scroll(cx.listener(move |_this, ev: &gpui_kit::ScrollEvent, _w, cx| {
            let (origin_x, origin_y, old_zoom) = VIEW_STATE.with(|cell| {
                let st = cell.borrow();
                (st.origin_x, st.origin_y, st.zoom)
            });
            let delta = ev.delta.pixel_delta(px(48.0));
            let dx = f32::from(delta.x);
            let dy = f32::from(delta.y);
            if !dx.is_finite() || !dy.is_finite() {
                return;
            }
            let is_zoom = ev.modifiers.control
                || ev.modifiers.platform
                || matches!(ev.delta, gpui_kit::ScrollDelta::Lines(_));
            if is_zoom {
                let raw_factor = (dy * 0.0018).exp();
                let factor = if raw_factor.is_finite() { raw_factor.clamp(0.7, 1.4) } else { 1.0 };
                let ax = f32::from(ev.position.x) - origin_x;
                let ay = f32::from(ev.position.y) - origin_y;
                VIEW_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    zoom_around(&mut st, sanitize_zoom(old_zoom) * factor, ax, ay);
                });
            } else {
                VIEW_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    let nx = st.pan_x + dx;
                    let ny = st.pan_y + dy;
                    if nx.is_finite() {
                        st.pan_x = nx;
                    }
                    if ny.is_finite() {
                        st.pan_y = ny;
                    }
                    st.fit_pending = false;
                });
            }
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
            cx.notify();
        }))
        .on_mouse_move(cx.listener(|_this, ev: &gpui_kit::MouseMoveEvent, _w, cx| {
            let mut changed = false;
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if st.dragging {
                    let mx = f32::from(ev.position.x);
                    let my = f32::from(ev.position.y);
                    let dx = mx - st.last_mx;
                    let dy = my - st.last_my;
                    if dx.is_finite() && dy.is_finite() && (dx.abs() > 0.5 || dy.abs() > 0.5) {
                        st.pan_x += dx;
                        st.pan_y += dy;
                        st.last_mx = mx;
                        st.last_my = my;
                        st.drag_moved = true;
                        changed = true;
                    }
                }
            });
            if changed {
                cx.notify();
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(|_this, _ev, _w, cx| {
            let was_dragging = VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let was = st.dragging;
                st.dragging = false;
                was
            });
            if was_dragging {
                cx.notify();
            }
        }))
        .on_mouse_up_out(MouseButton::Left, cx.listener(|_this, _ev, _w, cx| {
            let was_dragging = VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let was = st.dragging;
                st.dragging = false;
                was
            });
            if was_dragging {
                cx.notify();
            }
        }))
        .child(lines_canvas);

    let hit_test_layout: Option<Arc<graph_perf::CachedLayout>> = match lod {
        RenderLod::BatchRects => Some(Arc::clone(&layout_arc)),
        _ => None,
    };
    viewport = viewport.on_mouse_up(MouseButton::Left, cx.listener(move |_this, ev: &gpui_kit::MouseUpEvent, _w, cx| {
        let (was_drag, ox, oy) = VIEW_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            let d = st.drag_moved;
            st.drag_moved = false;
            st.dragging = false;
            (d, st.origin_x, st.origin_y)
        });
        if !was_drag {
            let mut hit_selected = false;
            if let Some(ref lay) = hit_test_layout {
                let (px, py, z) = VIEW_STATE.with(|cell| {
                    let st = cell.borrow();
                    (st.pan_x, st.pan_y, st.zoom)
                });
                if let Some((wx, wy)) = screen_to_world_point(f32::from(ev.position.x), f32::from(ev.position.y), ox, oy, px, py, z) {
                    if let Some(ni) = lay.quadtree.hit_test(&lay.positions, wx, wy, NODE_W, NODE_H) {
                        if let Some(k) = lay.keys.get(ni) {
                            write_selected(Some(k.clone()));
                            hit_selected = true;
                        }
                    }
                }
            }
            if !hit_selected {
                write_selected(None);
            }
            cx.notify();
        }
    }));

    let mut content = viewport;

    if node_count == 0 {
        let empty_msg = match scope {
            GraphScope::Workspace => "No sessions in this workspace",
            GraphScope::Session => "No active session to graph",
            GraphScope::All => "No sessions found",
        };
        let empty_hover = p.c(&p.bg_hover);
        let mut empty_box = div()
            .absolute()
            .inset_0()
            .px(px(24.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .child(icon("git-fork", 40.0, p.c(&p.text_faint)))
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.c(&p.text_secondary))
                    .child(empty_msg),
            );
        if scope != GraphScope::All {
            empty_box = empty_box.child(
                div()
                    .id("agent-graph-empty-show-all")
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(p.c(&p.bg_card))
                    .border_1()
                    .border_color(border_sub)
                    .cursor_pointer()
                    .hover(move |st| st.bg(empty_hover))
                    .text_size(px(11.0))
                    .text_color(accent)
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_click(cx.listener(|_this, _ev, _w, cx| {
                        cx.stop_propagation();
                        write_scope(GraphScope::All);
                        write_selected(None);
                        VIEW_STATE.with(|cell| {
                            let mut st = cell.borrow_mut();
                            st.fit_pending = true;
                        });
                        if let Ok(mut g) = inventory_cache().lock() {
                            g.last_fetch = None;
                        }
                        cx.notify();
                    }))
                    .child("Show All sessions"),
            );
        }
        content = content.child(empty_box);
    } else {
        match lod {
            RenderLod::FullCards => {
                let mut nodes_layer = div().absolute().inset_0().w_full().h_full();
                for &i in &visible_indices {
                    let Some(node) = nodes.get(i) else { continue };
                    let (x, y) = positions[i];
                    let is_sel = selected_local == Some(i);
                    nodes_layer = nodes_layer.child(render_node_card(
                        &node.card,
                        node.slot_idx.unwrap_or(usize::MAX),
                        &node.element_id,
                        &node.key,
                        &node.session_path,
                        node.slot_idx == Some(focus_slot) || is_sel,
                        x,
                        y,
                        pan_x,
                        pan_y,
                        zoom,
                        focus_idx,
                        None,
                        p,
                        cx,
                    ));
                }
                content = content.child(nodes_layer);
            }
            RenderLod::SimpleCards => {
                let mut nodes_layer = div().absolute().inset_0().w_full().h_full();
                for &i in &visible_indices {
                    let Some(node) = nodes.get(i) else { continue };
                    let (x, y) = positions[i];
                    nodes_layer = nodes_layer.child(render_simple_node_card(
                        node, x, y, pan_x, pan_y, zoom, selected_local == Some(i), p, cx,
                    ));
                }
                content = content.child(nodes_layer);
            }
            RenderLod::BatchRects => {
                // Batch all visible simplified node tiles on ONE canvas (paint_quad per tile).
                let mut items = Vec::with_capacity(visible_indices.len());
                for &i in &visible_indices {
                    let Some(node) = nodes.get(i) else { continue };
                    let (wx, wy) = positions[i];
                    items.push(BatchPaintItem {
                        x: pan_x + wx * zoom,
                        y: pan_y + wy * zoom,
                        w: NODE_W * zoom,
                        h: NODE_H * zoom,
                        status_c: status_color(p, &node.card.status),
                        focused: selected_local == Some(i),
                        cluster: false,
                    });
                }
                content = content.child(render_batch_nodes_layer(
                    items, p.c(&p.bg_card), border_sub, accent,
                ));
                // Clicking in BatchRects mode still selects the node under cursor via quadtree hit-test
                // on mouse down/up is already handled by background (clears selection), and double-click
                // zooms/fits. Selected node (if visible) gets a full interactive card overlay for popover focus.
                if let Some(si) = selected_local {
                    if visible_flag[si] {
                        let (wx, wy) = positions[si];
                        let node = &nodes[si];
                        content = content.child(render_node_card(
                            &node.card,
                            node.slot_idx.unwrap_or(usize::MAX),
                            &node.element_id,
                            &node.key,
                            &node.session_path,
                            true,
                            wx,
                            wy,
                            pan_x,
                            pan_y,
                            zoom,
                            focus_idx,
                            None,
                            p,
                            cx,
                        ));
                    }
                }
            }
            RenderLod::Clusters => {
                // Spatial cluster supernodes: aggregate nearby visible nodes into non-overlapping clusters.
                let cell_px = 42.0_f32;
                let clusters = compute_clusters(&visible_indices, positions, zoom, NODE_W, NODE_H, cell_px);
                let mut items = Vec::with_capacity(clusters.len().min(1200));
                let mut badges_layer = div().absolute().inset_0().w_full().h_full();
                for cl in clusters.iter().take(1200) {
                    let count = cl.members.len();
                    // Cluster tile grows gently with count (capped so clusters stay readable and compact).
                    let side_px: f32 = if count == 1 {
                        ((NODE_W * zoom).min(64.0)).max(10.0)
                    } else {
                        (24.0 + (count as f32).ln() * 12.0).min(96.0)
                    };
                    let (sx, sy) = (pan_x + cl.center.0 * zoom, pan_y + cl.center.1 * zoom);
                    let bx = sx - side_px * 0.5;
                    let by = sy - side_px * 0.5;
                    let status_c = status_color(p, &nodes[cl.representative].card.status);
                    items.push(BatchPaintItem {
                        x: bx,
                        y: by,
                        w: side_px,
                        h: side_px,
                        status_c,
                        focused: cl.members.contains(&focus_idx) || selected_local.map(|s| cl.members.contains(&s)).unwrap_or(false),
                        cluster: count > 1,
                    });
                    // Lightweight interactive cluster badge with count label. Click zooms into the cluster
                    // and expands it into real nodes, or selects the representative if double-clicked.
                    let rep = cl.representative;
                    let rep_key = nodes[rep].key.clone();
                    let rep_sp = nodes[rep].session_path.clone();
                    let rep_slot = nodes[rep].slot_idx.unwrap_or(usize::MAX);
                    let center_x = cl.center.0;
                    let center_y = cl.center.1;
                    badges_layer = badges_layer.child(
                        div()
                            .id(SharedString::from(format!("agent-graph-cluster-{}", rep)))
                            .absolute()
                            .left(px(bx))
                            .top(px(by))
                            .w(px(side_px))
                            .h(px(side_px))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.0))
                            .font_family(MONO_FONT)
                            .text_color(p.c(&p.text_primary))
                            .tooltip(tooltip_for(if count > 1 {
                                format!("{} sessions (click to expand)", count)
                            } else {
                                nodes[rep].card.name.clone()
                            }))
                            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, ev: &gpui_kit::ClickEvent, _w, cx| {
                                cx.stop_propagation();
                                if count <= 1 || ev.click_count() >= 2 {
                                    if ev.click_count() >= 2 {
                                        if rep_slot < this.sessions.len() {
                                            this.open_session_in_main_pane(rep_slot, cx);
                                        } else {
                                            open_session_path_in(this, &rep_sp, false, cx);
                                        }
                                    } else {
                                        write_selected(Some(rep_key.clone()));
                                        cx.notify();
                                    }
                                    return;
                                }
                                // Expand cluster: center on world point at single-node LOD.
                                if center_x.is_finite() && center_y.is_finite() {
                                    VIEW_STATE.with(|cell| {
                                        let mut st = cell.borrow_mut();
                                        let target_z = (sanitize_zoom(st.zoom) * 2.4).clamp(0.55, 1.4);
                                        let next_px = st.viewport_w * 0.5 - center_x * target_z;
                                        let next_py = st.viewport_h * 0.5 - center_y * target_z;
                                        if next_px.is_finite() && next_py.is_finite() {
                                            st.zoom = target_z;
                                            st.pan_x = next_px;
                                            st.pan_y = next_py;
                                        }
                                    });
                                }
                                cx.notify();
                            }))
                            .child(if count > 1 { count.to_string() } else { String::new() }),
                    );
                }
                content = content.child(render_batch_nodes_layer(items, p.c(&p.bg_card), border_sub, accent));
                content = content.child(badges_layer);

                // If the selected node is currently aggregated into a cluster, still show its detail card
                // floating beside the popover anchor via popover below (popover uses key directly).
            }
        }
    }

    // 2. Responsive top toolbar: constrained within pane width so controls never clip at 376px.
    let legend_running_color = p.c(&p.running);
    let legend_idle_color = p.c(&p.idle);
    let legend_saved_color = p.c(&p.text_faint);
    let show_legend_labels = vp_w >= 560.0;
    let show_legend_dots = vp_w >= 340.0;
    let ws_short = if scope == GraphScope::Workspace { workspace_label.clone() } else { scope.label().to_string() };
    let ws_tip = if scope == GraphScope::Workspace && !workspace_full_path.is_empty() {
        format!("Workspace: {}", workspace_full_path)
    } else {
        format!("Scope: {}", scope.label())
    };
    let lod_label = match lod {
        RenderLod::FullCards => format!("{} sessions", node_count),
        RenderLod::SimpleCards => format!("{} sessions ({} visible)", node_count, visible_count),
        RenderLod::BatchRects => format!("{} sessions (batch)", node_count),
        RenderLod::Clusters => format!("{} sessions (clusters)", node_count),
    };
    let legend_chip = |id: &'static str, label: &'static str, dot_col: Hsla, tip_txt: &'static str| {
        let mut chip = div()
            .id(SharedString::from(id))
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .px(px(2.0))
            .tooltip(tooltip_for(tip_txt))
            .child(div().w(px(6.0)).h(px(6.0)).rounded_full().flex_shrink_0().bg(dot_col));
        if show_legend_labels {
            chip = chip.child(
                div()
                    .text_size(px(9.5))
                    .text_color(text_muted)
                    .whitespace_nowrap()
                    .child(label),
            );
        }
        chip
    };
    let mut top_toolbar = div()
        .id("agent-graph-top-toolbar")
        .absolute()
        .left(px(10.0))
        .right(px(10.0))
        .top(px(10.0))
        .min_h(px(34.0))
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(8.0))
        .bg(p.c(&p.bg_card).alpha(0.94))
        .border_1()
        .border_color(border_sub)
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(px(6.0))
        .gap_y(px(4.0))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(|_ev, _w, cx: &mut gpui_kit::App| {
            cx.stop_propagation();
        })
        .child(scope_segment_btn(GraphScope::Workspace, scope == GraphScope::Workspace, p, cx))
        .child(scope_segment_btn(GraphScope::All, scope == GraphScope::All, p, cx))
        .child(scope_segment_btn(GraphScope::Session, scope == GraphScope::Session, p, cx))
        .child(
            div()
                .id("agent-graph-scope-context-label")
                .debug_selector(|| "agent-graph-scope-context-label".to_string())
                .flex_1()
                .min_w(px(64.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .px(px(2.0))
                .font_family(MONO_FONT)
                .text_size(px(10.5))
                .text_color(text_muted)
                .tooltip(tooltip_for(ws_tip.clone()))
                .child(if scope == GraphScope::Workspace {
                    if vp_w < 440.0 { ws_short } else { format!("Workspace: {}", ws_short) }
                } else {
                    lod_label
                }),
        )
        .child(
            div()
                .id("agent-graph-fit-top")
                .flex_shrink_0()
                .w(px(26.0))
                .h(px(24.0))
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |st| st.bg(p.c(&p.bg_hover)))
                .tooltip(tooltip_for("Refresh topology and fit to screen"))
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    cx.stop_propagation();
                    if let Ok(mut g) = inventory_cache().lock() {
                        g.last_fetch = None;
                    }
                    let target = match read_scope() {
                        GraphScope::All => InventoryTarget::All,
                        _ => InventoryTarget::Workspace,
                    };
                    request_graph_inventory(this, target, true);
                    VIEW_STATE.with(|cell| {
                        let mut st = cell.borrow_mut();
                        if st.viewport_measured {
                            apply_fit(&mut st);
                        }
                        st.fit_pending = !st.viewport_measured;
                    });
                    cx.notify();
                }))
                .child(icon("refresh", 13.0, text_muted)),
        );
    if show_legend_dots {
        top_toolbar = top_toolbar
            .child(legend_chip("ag-tip-legend-running", "Running", legend_running_color, "Running agent"))
            .child(legend_chip("ag-tip-legend-idle", "Idle", legend_idle_color, "Idle active agent"))
            .child(legend_chip("ag-tip-legend-saved", "Saved", legend_saved_color, "Saved / historical session"));
    }
    content = content.child(top_toolbar);

    // 3. Zoom toolbar (bottom right).
    let zoom_pct = format!("{}%", (zoom * 100.0).round() as u32);
    let hover_bg_p = p.c(&p.bg_hover);
    let hover_bg_p2 = hover_bg_p;
    content = content.child(
        div()
            .id("agent-graph-zoom-toolbar")
            .absolute()
            .right(px(12.0))
            .bottom(px(12.0))
            .h(px(32.0))
            .px(px(6.0))
            .rounded(px(8.0))
            .bg(p.c(&p.bg_card).alpha(0.94))
            .border_1()
            .border_color(border_sub)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                cx.stop_propagation();
            })
            .on_click(|_ev, _w, cx: &mut gpui_kit::App| {
                cx.stop_propagation();
            })
            .child(zoom_toolbar_icon_btn(
                "agent-graph-zoom-out",
                "minus",
                "Zoom out",
                text_muted,
                hover_bg_p,
                |st| {
                    let (ax, ay, z) = (st.viewport_w * 0.5, st.viewport_h * 0.5, sanitize_zoom(st.zoom));
                    zoom_around(st, z * (1.0 / 1.2), ax, ay);
                },
                cx,
            ))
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
                    .hover(move |st| st.bg(hover_bg_p2))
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
            .child(zoom_toolbar_icon_btn(
                "agent-graph-zoom-in",
                "plus",
                "Zoom in",
                text_muted,
                hover_bg_p,
                |st| {
                    let (ax, ay, z) = (st.viewport_w * 0.5, st.viewport_h * 0.5, sanitize_zoom(st.zoom));
                    zoom_around(st, z * 1.2, ax, ay);
                },
                cx,
            ))
            .child(zoom_toolbar_icon_btn(
                "agent-graph-zoom-fit",
                "maximize",
                "Fit to screen",
                text_muted,
                hover_bg_p2,
                |st| {
                    st.fit_pending = true;
                    apply_fit(st);
                    st.fit_pending = false;
                },
                cx,
            )),
    );

    // 4. Detail popover for the selected node (single click). O(1) lookup via layout keys.
    if let Some(si) = selected_local {
        if let Some(node) = nodes.get(si) {
            content = content.child(render_detail_popover(
                &node.card,
                node.slot_idx.unwrap_or(usize::MAX),
                &node.element_id,
                &node.session_path,
                vp_w,
                p,
                cx,
            ));
        }
    }

    content.into_any_element()
}


#[cfg(test)]
mod tests {
    use super::*;

    fn mk_session(name: &str, cwd: &str, parent: Option<usize>, role: AgentRole) -> AgentSessionData {
        let mut s = AgentSessionData::new_pending(name, cwd);
        s.name = name.to_string();
        s.cwd = cwd.to_string();
        s.parent_idx = parent;
        s.role = role;
        s.status = AgentStatus::Idle;
        s.model = "test/model".to_string();
        s
    }

    #[test]
    fn default_scope_is_workspace() {
        assert_eq!(default_graph_scope(), GraphScope::Workspace);
        // Thread-local default is Workspace as well.
        assert_eq!(read_scope(), GraphScope::Workspace);
    }

    #[test]
    fn workspace_normalization_handles_slashes_case_and_trailing() {
        assert_eq!(
            normalize_workspace_key(r"C:\Dev\prime-agent-desktop\"),
            normalize_workspace_key("c:/dev/prime-agent-desktop")
        );
        #[cfg(not(windows))]
        {
            assert_eq!(
                normalize_workspace_key("/Users/Alice/Dev/App/"),
                "/Users/Alice/Dev/App"
            );
            assert_ne!(
                normalize_workspace_key("/home/alice/Proj"),
                normalize_workspace_key("/home/alice/proj")
            );
        }
    }

    #[test]
    fn workspace_scope_filters_by_cwd_and_normalizes_cross_workspace_parents() {
        // Multi-workspace topology:
        // 0: root A (ws-a) -> 1: child A1 (ws-a), 2: child A2 (cross-spawned into ws-b)
        // 3: root B (ws-b) -> 4: child B1 (ws-b)
        let sessions = vec![
            mk_session("root-a", r"C:\ws-a", None, AgentRole::Root),
            mk_session("child-a1", r"C:\ws-a", Some(0), AgentRole::Child),
            mk_session("child-a2-cross", r"C:\ws-b", Some(0), AgentRole::Child),
            mk_session("root-b", r"C:\ws-b", None, AgentRole::Root),
            mk_session("child-b1", r"C:\ws-b", Some(3), AgentRole::Child),
        ];
        let parents: Vec<Option<usize>> = sessions.iter().map(|s| s.parent_idx).collect();
        let cwds: Vec<String> = sessions.iter().map(|s| s.cwd.clone()).collect();

        let (picked_a, _, _) = workspace_scope_indices(&cwds, &parents, &sessions, 0, None);
        assert_eq!(picked_a, vec![0, 1], "Workspace scope only picks current cwd (ws-a)");

        let (picked_b, _, _) = workspace_scope_indices(&cwds, &parents, &sessions, 3, None);
        assert_eq!(picked_b, vec![2, 3, 4], "ws-b picks child-a2-cross, root-b and child-b1");

        // Node 2's parent (slot 0) is outside ws-b -> its parent in the subset must normalize to None.
        let local_of: HashMap<usize, usize> = picked_b.iter().enumerate().map(|(i, &o)| (o, i)).collect();
        let local_parents: Vec<Option<usize>> = picked_b
            .iter()
            .map(|&orig| parents[orig].and_then(|p| local_of.get(&p).copied()))
            .collect();
        assert_eq!(local_parents[0], None, "cross-workspace parent normalized to None (orphan root)");
        assert_eq!(local_parents[2], Some(1), "root-b -> child-b1 edge preserved inside workspace");

        let pos = compute_scoped_layout(&local_parents);
        // No two nodes overlap.
        for i in 0..pos.len() {
            for j in (i + 1)..pos.len() {
                let overlap = (pos[i].0 - pos[j].0).abs() < NODE_W - 0.1
                    && (pos[i].1 - pos[j].1).abs() < NODE_H - 0.1;
                assert!(!overlap, "nodes {} and {} must not overlap: {:?}", i, j, (pos[i], pos[j]));
            }
        }
    }

    #[test]
    fn session_scope_selects_single_tree_root_and_descendants() {
        // 0: root-a, 1: child-a (parent 0), 2: grandchild-a (parent 1), 3: root-b, 4: child-b (parent 3)
        let parents = vec![None, Some(0), Some(1), None, Some(3)];
        assert_eq!(select_session_tree_indices(&parents, 2), vec![0, 1, 2], "grandchild picks its whole root tree");
        assert_eq!(select_session_tree_indices(&parents, 4), vec![3, 4], "child-b picks root-b tree only");
        assert_eq!(select_session_tree_indices(&parents, 0), vec![0, 1, 2]);
    }

    #[test]
    fn all_scope_keeps_all_sessions_and_forest_layout_separates_roots() {
        let parents = vec![None, Some(0), None, Some(2), None, None];
        let n = parents.len();
        // All scope selects every index 0..n.
        let all_indices: Vec<usize> = (0..n).collect();
        assert_eq!(all_indices.len(), n);
        let pos = compute_scoped_layout(&parents);
        assert_eq!(pos.len(), n);
        for i in 0..n {
            for j in (i + 1)..n {
                let overlap = (pos[i].0 - pos[j].0).abs() < NODE_W - 0.1
                    && (pos[i].1 - pos[j].1).abs() < NODE_H - 0.1;
                assert!(!overlap, "forest roots must not overlap ({} vs {})", i, j);
            }
        }
    }

    #[test]
    fn session_cwd_prefers_struct_field_then_cache_summary() {
        let s = mk_session("x", "", None, AgentRole::Root);
        let item = serde_json::json!({ "cwd": "D:/projects/demo" });
        assert_eq!(session_cwd_for_core(&s, Some(&item), None), "D:/projects/demo");
        let s2 = mk_session("y", "D:/other", None, AgentRole::Root);
        assert_eq!(session_cwd_for_core(&s2, Some(&item), None), "D:/other");
    }

    fn build_synthetic_app_nodes(count: usize) -> (Vec<GraphNode>, Vec<Option<usize>>) {
        let mut nodes = Vec::with_capacity(count);
        let mut parents = Vec::with_capacity(count);
        for i in 0..count {
            // 12 root trees with 3-6 levels of branching and long cwd paths.
            let p = if i < 12 || i % 29 == 0 {
                None
            } else {
                Some((i / 4).min(i - 1))
            };
            parents.push(p);
            let cwd = format!("C:\\Users\\Developer\\Workspaces\\project-{}\\packages\\core-module-{}", i % 7, i % 31);
            let key = format!("stress:session-{:05}-act-{:016x}", i, (i as u64) * 2654435761u64);
            nodes.push(GraphNode {
                key_hash: graph_perf::key_hash_of(&key),
                key: key.clone(),
                element_id: format!("agent-graph-node-stress-{}", i),
                slot_idx: None,
                session_path: format!("C:/Users/Developer/.prime/sessions/{:05}-long-session-file-name.jsonl", i),
                active_id: format!("act-{:05}", i),
                session_id: format!("sess-{:05}", i),
                parent_refs: Vec::new(),
                card: mk_session(&format!("Agent session {}", i), &cwd, p, if p.is_some() { AgentRole::Child } else { AgentRole::Root }),
            });
        }
        (nodes, parents)
    }

    #[test]
    fn test_high_perf_merge_layout_2000_and_5000_stress() {
        use std::time::Instant;
        for &count in &[2000usize, 5000usize] {
            let (nodes, parents) = build_synthetic_app_nodes(count);
            let keys: Vec<String> = nodes.iter().map(|n| n.key.clone()).collect();
            let khashes: Vec<u64> = nodes.iter().map(|n| n.key_hash).collect();
            let cache = layout_cache();
            let tag = 900 + count as u64;

            let t0 = Instant::now();
            let (layout, hit, inner_ms) = cache.get_or_compute_prehashed(
                tag, &khashes, &keys, &parents, NODE_W, NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
            );
            let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert!(!hit);
            eprintln!("[CANVAS PERF] count={} cold merge_and_layout = {:.2} ms (inner {:.2} ms)", count, cold_ms, inner_ms);
            assert!(cold_ms < 2000.0, "cold merge_and_layout too slow: {:.2} ms", cold_ms);

            // 100 cache-hit frames with varying pan/zoom via quadtree culling.
            let center = layout.positions[count / 3];
            let t1 = Instant::now();
            let mut sum_vis = 0usize;
            for frame in 0..100u32 {
                let zoom = 0.65 + (frame % 12) as f32 * 0.03;
                let pan_x = 140.0 - (frame % 10) as f32 * 4.0;
                let pan_y = -80.0 + (frame % 10) as f32 * 3.0;
                let (l2, hit2, _) = cache.get_or_compute_prehashed(
                    tag, &khashes, &keys, &parents, NODE_W, NODE_H, DEFAULT_COL_GAP, DEFAULT_ROW_GAP,
                );
                assert!(hit2, "expected cache hit");
                let world = RectF {
                    x: center.0 - pan_x / zoom,
                    y: center.1 - pan_y / zoom,
                    w: 1280.0 / zoom,
                    h: 800.0 / zoom,
                };
                let vis = l2.quadtree.visible_indices(&l2.positions, &world, NODE_W, NODE_H);
                assert!(vis.len() < count / 3, "culling returned too many nodes: {}", vis.len());
                sum_vis += vis.len();
            }
            let cached_ms = t1.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "[CANVAS PERF] count={} 100 cached pan/zoom+quadtree cull frames = {:.3} ms total, {:.4} ms/frame, avg visible={}",
                count, cached_ms, cached_ms / 100.0, sum_vis / 100
            );
            assert!(cached_ms < 50.0, "100 cached frames too slow: {:.2} ms", cached_ms);

            // Explicit 5% visibility test: construct a viewport containing ~5% of nodes by area.
            // Pick a viewport sized to ~sqrt(0.05) of bounding box side.
            let mut min_x = f32::MAX; let mut max_x = f32::MIN;
            let mut min_y = f32::MAX; let mut max_y = f32::MIN;
            for &(x, y) in &layout.positions {
                min_x = min_x.min(x); max_x = max_x.max(x);
                min_y = min_y.min(y); max_y = max_y.max(y);
            }
            let anchor_pt = layout.positions[count / 2];
            let mut w_side = (max_x - min_x) * 0.24;
            let mut h_side = (max_y - min_y) * 0.24;
            // Adjust box size so roughly ~5% of nodes fall inside (deterministic binary search on side scale).
            let mut scale = 1.0_f32;
            for _ in 0..10 {
                w_side = (max_x - min_x).sqrt() * scale * 2.0;
                h_side = (max_y - min_y).sqrt() * scale * 2.0;
                let box_test = RectF { x: anchor_pt.0 - w_side * 0.5, y: anchor_pt.1 - h_side * 0.5, w: w_side, h: h_side };
                let cnt = layout.quadtree.visible_indices(&layout.positions, &box_test, NODE_W, NODE_H).len();
                if (cnt as f64) > count as f64 * 0.05 { scale *= 0.8; } else { scale *= 1.12; }
            }
            let world = RectF {
                x: anchor_pt.0 - w_side * 0.5,
                y: anchor_pt.1 - h_side * 0.5,
                w: w_side,
                h: h_side,
            };
            let vis = layout.quadtree.visible_indices(&layout.positions, &world, NODE_W, NODE_H);
            let brute: Vec<usize> = (0..count).filter(|&i| {
                let (x, y) = layout.positions[i];
                (RectF { x, y, w: NODE_W, h: NODE_H }).intersects(&world)
            }).collect();
            assert_eq!(vis, brute, "culling must return exact visible indices");
            assert!(vis.len() < count / 5, "expected far fewer visible than total, got {}", vis.len());
            eprintln!("[CANVAS PERF] count={} 5%-area viewport visible = {} ({:.2}%)", count, vis.len(), vis.len() as f64 * 100.0 / count as f64);
        }
    }

    #[test]
    fn test_pool_dedup_is_linear_and_token_indexed() {
        let mut pool = NodePool::new();
        let long_cwd = "C:\\very\\long\\path\\that\\would\\otherwise\\be\\normalized\\repeatedly\\for\\every\\pair\\in\\pool";
        for i in 0..2000 {
            let p = format!("C:/sessions/file-{}.jsonl", i % 1500); // 500 duplicates
            let n = GraphNode {
                key: format!("k{}", i),
                key_hash: 0,
                element_id: String::new(),
                slot_idx: None,
                session_path: p.clone(),
                active_id: format!("act-{}", i % 1500),
                session_id: format!("sid-{}", i % 1500),
                parent_refs: Vec::new(),
                card: mk_session("n", long_cwd, None, AgentRole::Root),
            };
            pool.push_dedup(n);
        }
        assert_eq!(pool.nodes.len(), 1500, "O(1) token dedup must merge duplicates by path/id");
    }

    #[test]
    fn test_canvas_pan_zoom_fit_and_hit_math_guard_nan_inf_and_zero_zoom() {
        assert_eq!(compute_fit(&[(0.0, 0.0)], f32::NAN, 600.0), (0.0, 0.0, 1.0));
        assert_eq!(compute_fit(&[(f32::NAN, f32::INFINITY)], 800.0, 600.0), (0.0, 0.0, 1.0));
        let (px, py, z) = compute_fit(&[(f32::NAN, 0.0), (10.0, 20.0)], 800.0, 600.0);
        assert!(px.is_finite() && py.is_finite() && z.is_finite() && z >= MIN_ZOOM);

        let mut vs = CanvasViewState::default();
        vs.zoom = 0.0;
        zoom_around(&mut vs, 1.5, 400.0, 300.0);
        assert!(vs.zoom.is_finite() && vs.pan_x.is_finite() && vs.pan_y.is_finite());

        let snap = (vs.zoom, vs.pan_x, vs.pan_y);
        zoom_around(&mut vs, f32::NAN, 400.0, 300.0);
        assert_eq!((vs.zoom, vs.pan_x, vs.pan_y), snap);

        assert!(screen_to_world_point(100.0, 100.0, 0.0, 0.0, 0.0, 0.0, 0.0).is_none());
        assert!(screen_to_world_point(f32::NAN, 100.0, 0.0, 0.0, 0.0, 0.0, 1.0).is_none());
        let rect = world_viewport_rect(f32::NAN, 0.0, 800.0, 600.0, 0.0);
        assert!(rect.x.is_finite() && rect.y.is_finite() && rect.w.is_finite() && rect.h.is_finite());
    }

    #[test]
    fn test_batch_quad_origin_offsets_and_guards_non_finite() {
        assert_eq!(
            batch_quad_origin(920.0, 72.0, 15.0, 28.0),
            Some((935.0, 100.0))
        );
        assert_eq!(batch_quad_origin(f32::NAN, 72.0, 15.0, 28.0), None);
        assert_eq!(batch_quad_origin(920.0, f32::INFINITY, 15.0, 28.0), None);
        assert_eq!(batch_quad_origin(920.0, 72.0, f32::NEG_INFINITY, 28.0), None);
        assert_eq!(batch_quad_origin(920.0, 72.0, 15.0, f32::NAN), None);
        assert_eq!(batch_quad_origin(f32::MAX, 0.0, f32::MAX, 0.0), None);
    }

    #[test]
    fn test_six_disconnected_sessions_fit_compactly_in_side_pane() {
        let parents = vec![None; 6];
        let positions = compute_layout(&parents);
        assert_eq!(positions.len(), 6);
        let min_x = positions.iter().map(|p| p.0).fold(f32::MAX, f32::min);
        let max_x = positions.iter().map(|p| p.0 + NODE_W).fold(f32::MIN, f32::max);
        let width = max_x - min_x;
        assert!(width <= 700.0, "expected compact width <= 700, got {}", width);

        let (pan_x, pan_y, zoom) = compute_fit(&positions, 420.0, 650.0);
        assert!(pan_x.is_finite() && pan_y.is_finite() && zoom.is_finite());
        assert!(zoom >= 0.45, "expected readable zoom >= 0.45 for 6 sessions in 420x650 pane, got {}", zoom);
    }
}