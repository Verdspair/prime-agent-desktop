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

use crate::components::graph_messages::{
    self, build_graph_edge_metadata, route_message_bezier, route_spawn_bezier, CubicBezier,
    EdgeDirectionRole, EdgeSelection, GraphMessageEdge, GraphNodeRef,
};
use crate::components::graph_perf;

use graph_perf::{
    choose_lod, compute_clusters, enforce_no_overlaps, LayoutCache, RectF, RenderLod,
    DEFAULT_COL_GAP, DEFAULT_NODE_H, DEFAULT_NODE_W, DEFAULT_ROW_GAP,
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

const NODE_DRAG_THRESHOLD_PX: f32 = 4.0;
const EDGE_HIT_MSG_PX: f32 = 10.5;
const EDGE_HIT_SPAWN_PX: f32 = 9.0;

#[derive(Clone, Debug)]
struct NodeDragState {
    scope_tag: u64,
    node_key: String,
    node_idx: usize,
    start_mx: f32,
    start_my: f32,
    start_wx: f32,
    start_wy: f32,
    moved: bool,
}

struct CanvasViewState {
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    dragging: bool,
    drag_moved: bool,
    dragging_node: Option<NodeDragState>,
    suppress_next_node_click: bool,
    manual_positions: HashMap<u64, HashMap<String, (f32, f32)>>,
    show_message_edges: bool,
    hovered_edge: Option<EdgeSelection>,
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
            dragging_node: None,
            suppress_next_node_click: false,
            manual_positions: HashMap::new(),
            show_message_edges: true,
            hovered_edge: None,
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
    static SELECTED_EDGE: RefCell<Option<EdgeSelection>> = const { RefCell::new(None) };
    static EXPANDED_EDGE_MSGS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static LAST_SEEN_MSG_EPOCH: Cell<u64> = const { Cell::new(0) };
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
    if sel.is_some() {
        SELECTED_EDGE.with(|c| *c.borrow_mut() = None);
    }
    SELECTED_NODE_SESSION.with(|c| *c.borrow_mut() = sel);
}

fn read_selected_edge() -> Option<EdgeSelection> {
    SELECTED_EDGE.with(|c| c.borrow().clone())
}

fn write_selected_edge(sel: Option<EdgeSelection>) {
    if sel.is_some() {
        SELECTED_NODE_SESSION.with(|c| *c.borrow_mut() = None);
    }
    SELECTED_EDGE.with(|c| *c.borrow_mut() = sel);
}

fn is_edge_msg_expanded(msg_key: &str) -> bool {
    EXPANDED_EDGE_MSGS.with(|c| c.borrow().contains(msg_key))
}

fn toggle_edge_msg_expanded(msg_key: &str) {
    EXPANDED_EDGE_MSGS.with(|c| {
        let mut s = c.borrow_mut();
        if !s.remove(msg_key) {
            if s.len() > 256 {
                s.clear();
            }
            s.insert(msg_key.to_string());
        }
    });
}

fn start_node_drag(scope_t: u64, node_key: String, node_idx: usize, mx: f32, my: f32, wx: f32, wy: f32) {
    VIEW_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.dragging = false;
        st.drag_moved = false;
        st.suppress_next_node_click = false;
        st.dragging_node = Some(NodeDragState {
            scope_tag: scope_t,
            node_key,
            node_idx,
            start_mx: mx,
            start_my: my,
            start_wx: wx,
            start_wy: wy,
            moved: false,
        });
    });
}

/// Update active node drag position from mouse coordinates. Returns `true` if the node moved.
fn step_node_drag(st: &mut CanvasViewState, mx: f32, my: f32) -> bool {
    if !mx.is_finite() || !my.is_finite() {
        return false;
    }
    let zoom = sanitize_zoom(st.zoom);
    let Some(ref mut drag) = st.dragging_node else {
        return false;
    };
    let dx = mx - drag.start_mx;
    let dy = my - drag.start_my;
    if !dx.is_finite() || !dy.is_finite() {
        return false;
    }
    if !drag.moved && dx.hypot(dy) < NODE_DRAG_THRESHOLD_PX {
        return false;
    }
    drag.moved = true;
    st.suppress_next_node_click = true;
    let nwx = drag.start_wx + dx / zoom;
    let nwy = drag.start_wy + dy / zoom;
    if !nwx.is_finite() || !nwy.is_finite() {
        return false;
    }
    let scope_t = drag.scope_tag;
    let key = drag.node_key.clone();
    let idx = drag.node_idx;
    st.manual_positions
        .entry(scope_t)
        .or_default()
        .insert(key, (nwx, nwy));
    if let Some(slot) = st.positions.get_mut(idx) {
        *slot = (nwx, nwy);
    }
    st.fit_pending = false;
    true
}

/// Finish any active node drag. Returns `(was_dragging_node, actually_moved)`.
fn finish_node_drag(st: &mut CanvasViewState) -> (bool, bool) {
    if let Some(drag) = st.dragging_node.take() {
        if drag.moved {
            st.suppress_next_node_click = true;
        }
        (true, drag.moved)
    } else {
        (false, false)
    }
}

fn take_suppress_next_node_click() -> bool {
    VIEW_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let sup = st.suppress_next_node_click;
        st.suppress_next_node_click = false;
        st.dragging_node = None;
        sup
    })
}

fn reset_auto_layout_for_scope(scope_t: u64) {
    layout_cache().invalidate_scope(scope_t);
    VIEW_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.manual_positions.remove(&scope_t);
        st.dragging_node = None;
        st.suppress_next_node_click = false;
        st.layout_fingerprint = 0;
        st.fit_pending = true;
    });
}

/// Distinct semantic color for Message `Send` edges (Violet/Purple across both dark & light themes,
/// always well separated from `Receive` green, `accent`, `running` cyan, and neutral `Spawn` gray).
fn edge_send_color(p: &ThemePalette) -> Hsla {
    let sib = p.c(&p.sibling);
    let run = p.c(&p.running);
    let hue_sep = {
        let d = (sib.h - run.h).abs();
        d.min(1.0 - d)
    };
    if hue_sep >= 0.12 {
        // cool-abyss (#a7a6e8), neutral-graphite (#bc9fdf), trans-aurora (#cbb8ff), trans-kawaii (#6d4ac2)
        sib
    } else {
        // warm-slate where `sibling` is cyan: use high-contrast luminous violet matching theme lightness.
        let is_light = p.c(&p.bg_base).l > 0.5;
        Hsla {
            h: 266.0 / 360.0,
            s: 0.72,
            l: if is_light { 0.46 } else { 0.74 },
            a: 1.0,
        }
    }
}

/// Distinct semantic color for Message `Receive` edges (Emerald Green across both dark & light themes).
fn edge_receive_color(p: &ThemePalette) -> Hsla {
    p.c(&p.success)
}

fn edge_color_for_role(p: &ThemePalette, role: EdgeDirectionRole) -> Hsla {
    match role {
        EdgeDirectionRole::Send => edge_send_color(p),
        EdgeDirectionRole::Receive => edge_receive_color(p),
    }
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


#[allow(clippy::too_many_arguments)]
fn render_node_card(
    s: &crate::mock::AgentSessionData,
    idx: usize,
    local_idx: usize,
    cur_scope_tag: u64,
    is_being_dragged: bool,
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
    let is_focus = force_focus || is_being_dragged || selected_idx == Some(idx);
    let is_running = matches!(s.status, AgentStatus::Running);
    let accent = p.c(&p.accent);
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let border_col = if is_being_dragged {
        accent
    } else if is_focus {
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
    let node_tip = format!("{} — Drag to move · Click to select · Double-click to Focus", s.name);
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
    let selection_key_drag = selection_key.to_string();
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
        .bg(if is_being_dragged { p.c(&p.bg_elevated) } else { p.c(&p.bg_card) })
        .border(px(if is_being_dragged { 2.0 } else if is_focus { 1.5 } else { 1.0 } * zoom))
        .border_color(border_col)
        .when(is_being_dragged, |d| d.shadow_lg())
        .hover(move |st| st.bg(card_hover_bg).border_color(card_hover_border))
        .px(px(pad_x))
        .py(px(pad_y))
        .flex()
        .flex_col()
        .justify_between()
        .when(is_being_dragged, |d| d.cursor_grabbing())
        .when(!is_being_dragged, |d| d.cursor_grab())
        .tooltip(tooltip_for(format!("{} ({})", node_tip, role_badge)))
        .on_mouse_down(MouseButton::Left, cx.listener(move |_this, ev: &gpui_kit::MouseDownEvent, _w, cx| {
            cx.stop_propagation();
            if ev.click_count < 2 {
                start_node_drag(
                    cur_scope_tag,
                    selection_key_drag.clone(),
                    local_idx,
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    x,
                    y,
                );
            } else {
                VIEW_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    st.suppress_next_node_click = false;
                    st.dragging_node = None;
                });
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(move |_this, _ev: &gpui_kit::MouseUpEvent, _w, cx| {
            let (was_node, moved) = VIEW_STATE.with(|cell| finish_node_drag(&mut cell.borrow_mut()));
            if was_node && moved {
                cx.stop_propagation();
                cx.notify();
            }
        }))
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
            if take_suppress_next_node_click() {
                return;
            }
            if ev.click_count() >= 2 {
                write_selected(None);
                write_selected_edge(None);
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
        .on_mouse_up(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_scroll(|_ev, _w, cx: &mut gpui_kit::App| {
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

/// Render the interactive Edge Details popover for either a Message (`Send` / `Receive`) edge
/// or a Spawn (Parent -> Child hierarchy) edge.
#[allow(clippy::too_many_arguments)]
fn render_edge_detail_popover(
    selection: &EdgeSelection,
    nodes: &[GraphNode],
    message_edges: &[GraphMessageEdge],
    spawn_tasks: &HashMap<(usize, usize), String>,
    vp_w: f32,
    vp_h: f32,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Option<AnyElement> {
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let border_sub = p.c(&p.border_subtle);
    let border_strong = p.c(&p.border_strong);
    let hover_bg = p.c(&p.bg_hover);
    let bg_card = p.c(&p.bg_card);
    let bg_elevated = p.c(&p.bg_elevated);
    let send_col = edge_send_color(p);
    let recv_col = edge_receive_color(p);

    let pop_w = if vp_w > 40.0 {
        (vp_w - 24.0).clamp(250.0, 384.0)
    } else {
        360.0
    };
    let list_max_h = if vp_h > 260.0 {
        (vp_h - 230.0).clamp(140.0, 320.0)
    } else {
        180.0
    };

    let open_node_action = |node_slot: Option<usize>, node_path: String, split: bool| {
        move |this: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>| {
            write_selected_edge(None);
            if let Some(si) = node_slot {
                if si < this.sessions.len() {
                    if split {
                        this.open_agent_beside(si, cx);
                    } else {
                        this.open_session_in_main_pane(si, cx);
                    }
                    cx.notify();
                    return;
                }
            }
            if !node_path.is_empty() {
                open_session_path_in(this, &node_path, split, cx);
            }
        }
    };

    match selection {
        EdgeSelection::Message { key, .. } => {
            let edge = message_edges.iter().find(|e| e.key == *key)?;
            let from_node = nodes.get(edge.from_idx)?;
            let to_node = nodes.get(edge.to_idx)?;
            let edge_col = edge_color_for_role(p, edge.visual_kind);
            let (dir_icon, kind_label) = match edge.visual_kind {
                EdgeDirectionRole::Send => ("send", "Send"),
                EdgeDirectionRole::Receive => ("mail", "Receive"),
            };

            let reverse_edge = message_edges
                .iter()
                .find(|e| e.from_idx == edge.to_idx && e.to_idx == edge.from_idx);

            let from_key_sel = from_node.key.clone();
            let to_key_sel = to_node.key.clone();
            let from_slot = from_node.slot_idx;
            let to_slot = to_node.slot_idx;
            let from_path = from_node.session_path.clone();
            let to_path = to_node.session_path.clone();

            let mut summary_parts = vec![edge.role_summary.clone()];
            if edge.delivered_count > 0 {
                summary_parts.push(format!("{} delivered", edge.delivered_count));
            }
            if edge.queued_count > 0 {
                summary_parts.push(format!("{} queued", edge.queued_count));
            }
            let summary_line = summary_parts.join(" · ");

            // Scrollable message timeline (most recent first or chronological — chronological with clear numbering).
            let mut msg_list = div()
                .id("ag-edge-msg-scroll")
                .w_full()
                .max_h(px(list_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .pr(px(2.0));

            let base_num = edge.total_count.saturating_sub(edge.messages.len());
            for (mi, item) in edge.messages.iter().enumerate() {
                let seq = base_num + mi + 1;
                let msg_key = format!("{}#{}", edge.key, seq);
                let expanded = is_edge_msg_expanded(&msg_key);
                let body_chars = item.body.chars().count();
                let is_long = body_chars > 220;
                let shown_body: String = if !is_long || expanded {
                    item.body.clone()
                } else {
                    let mut s: String = item.body.chars().take(220).collect();
                    s.push_str("…");
                    s
                };
                let delivery_lower = item.delivery.to_ascii_lowercase();
                let (deliv_col, deliv_label) = if item.observed_received || delivery_lower.contains("deliver") {
                    (p.c(&p.success), "Delivered")
                } else if delivery_lower.contains("queue") {
                    (p.c(&p.warning), "Queued")
                } else {
                    (edge_col, "Sent")
                };
                let copy_body = item.body.clone();
                let toggle_key = msg_key.clone();
                let short_id: String = if item.id.is_empty() {
                    String::new()
                } else {
                    item.id.chars().take(20).collect()
                };

                let mut item_card = div()
                    .w_full()
                    .rounded(px(6.0))
                    .bg(bg_card.alpha(0.9))
                    .border_1()
                    .border_color(border_sub.alpha(0.85))
                    .p(px(7.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(9.5))
                                    .text_color(text_muted)
                                    .child(format!("#{}", seq)),
                            )
                            .child(
                                div()
                                    .w(px(5.5))
                                    .h(px(5.5))
                                    .rounded_full()
                                    .flex_shrink_0()
                                    .bg(deliv_col),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(deliv_col)
                                    .child(deliv_label),
                            )
                            .when(!item.role.is_empty(), |d| {
                                d.child(
                                    div()
                                        .px(px(4.0))
                                        .py(px(0.5))
                                        .rounded(px(3.0))
                                        .bg(border_sub.alpha(0.45))
                                        .text_size(px(8.5))
                                        .text_color(text_muted)
                                        .child(item.role.clone()),
                                )
                            })
                            .when(!item.time_short.is_empty(), |d| {
                                let ts_tip = if item.timestamp_raw.is_empty() {
                                    item.time_short.clone()
                                } else {
                                    item.timestamp_raw.clone()
                                };
                                d.child(
                                    div()
                                        .id(SharedString::from(format!("ag-edge-ts-{}", seq)))
                                        .font_family(MONO_FONT)
                                        .text_size(px(9.5))
                                        .text_color(text_muted)
                                        .tooltip(tooltip_for(ts_tip))
                                        .child(item.time_short.clone()),
                                )
                            })
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id(SharedString::from(format!("ag-edge-copy-{}", seq)))
                                    .w(px(20.0))
                                    .h(px(20.0))
                                    .rounded(px(4.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |st| st.bg(hover_bg))
                                    .tooltip(tooltip_for("Copy message text"))
                                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                        cx.stop_propagation();
                                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_body.clone()));
                                    }))
                                    .child(icon("copy", 11.0, text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_size(px(11.0))
                            .text_color(text_primary)
                            .child(shown_body),
                    );

                if is_long || !short_id.is_empty() {
                    let mut foot = div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0));
                    if !short_id.is_empty() {
                        foot = foot.child(
                            div()
                                .font_family(MONO_FONT)
                                .text_size(px(9.0))
                                .text_color(p.c(&p.text_faint))
                                .child(short_id),
                        );
                    } else {
                        foot = foot.child(div());
                    }
                    if is_long {
                        foot = foot.child(
                            div()
                                .id(SharedString::from(format!("ag-edge-exp-{}", seq)))
                                .px(px(5.0))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .hover(move |st| st.bg(hover_bg))
                                .text_size(px(9.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(edge_col)
                                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    toggle_edge_msg_expanded(&toggle_key);
                                    cx.notify();
                                }))
                                .child(if expanded { "Show less" } else { "Expand" }),
                        );
                    }
                    item_card = item_card.child(foot);
                }

                msg_list = msg_list.child(item_card);
            }

            let mut card = div()
                .id("agent-graph-edge-popover")
                .debug_selector(|| "agent-graph-edge-popover".to_string())
                .absolute()
                .left(px(12.0))
                .bottom(px(52.0))
                .w(px(pop_w))
                .rounded(px(8.0))
                .bg(bg_elevated.alpha(0.97))
                .border_1()
                .border_color(edge_col.alpha(0.65))
                .shadow_lg()
                .p(px(11.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, |_ev, _w, cx| {
                    cx.stop_propagation();
                })
                .on_scroll(|_ev, _w, cx: &mut gpui_kit::App| {
                    cx.stop_propagation();
                })
                .on_click(|_ev, _w, cx: &mut gpui_kit::App| {
                    cx.stop_propagation();
                })
                // Header row
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(icon(dir_icon, 13.0, edge_col))
                        .child(
                            div()
                                .px(px(5.5))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(edge_col.alpha(0.18))
                                .border_1()
                                .border_color(edge_col.alpha(0.45))
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(edge_col)
                                .child(kind_label),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(text_primary)
                                .child(format!("{} → {}", edge.from_name, edge.to_name)),
                        )
                        .child(
                            div()
                                .px(px(5.0))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(bg_card)
                                .font_family(MONO_FONT)
                                .text_size(px(9.5))
                                .text_color(text_secondary)
                                .child(format!("{} msg{}", edge.total_count, if edge.total_count == 1 { "" } else { "s" })),
                        )
                        .child(
                            div()
                                .id("ag-edge-pop-close")
                                .w(px(22.0))
                                .h(px(22.0))
                                .rounded(px(5.0))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |st| st.bg(hover_bg))
                                .tooltip(tooltip_for("Close edge details"))
                                .on_click(cx.listener(|_this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    write_selected_edge(None);
                                    cx.notify();
                                }))
                                .child(icon("x", 12.0, text_muted)),
                        ),
                )
                // Summary + clickable endpoints
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(5.0))
                        .child(
                            div()
                                .id("ag-edge-from-chip")
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(bg_card)
                                .border_1()
                                .border_color(border_sub)
                                .cursor_pointer()
                                .hover(move |st| st.bg(hover_bg))
                                .text_size(px(10.0))
                                .text_color(text_secondary)
                                .tooltip(tooltip_for("Select sender node"))
                                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    write_selected(Some(from_key_sel.clone()));
                                    cx.notify();
                                }))
                                .child(format!("From: {}", from_node.card.name)),
                        )
                        .child(icon("arrow-right", 10.0, text_muted))
                        .child(
                            div()
                                .id("ag-edge-to-chip")
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(bg_card)
                                .border_1()
                                .border_color(border_sub)
                                .cursor_pointer()
                                .hover(move |st| st.bg(hover_bg))
                                .text_size(px(10.0))
                                .text_color(text_secondary)
                                .tooltip(tooltip_for("Select receiver node"))
                                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    write_selected(Some(to_key_sel.clone()));
                                    cx.notify();
                                }))
                                .child(format!("To: {}", to_node.card.name)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(px(10.0))
                                .text_color(text_muted)
                                .child(summary_line),
                        )
                        .when_some(reverse_edge, |d, rev| {
                            let rev_col = edge_color_for_role(p, rev.visual_kind);
                            let rev_label = match rev.visual_kind {
                                EdgeDirectionRole::Send => format!("Send ({})", rev.total_count),
                                EdgeDirectionRole::Receive => format!("Receive ({})", rev.total_count),
                            };
                            let rev_sel = EdgeSelection::Message {
                                key: rev.key.clone(),
                                from_key: rev.from_key.clone(),
                                to_key: rev.to_key.clone(),
                            };
                            d.child(
                                div()
                                    .id("ag-edge-switch-reverse")
                                    .debug_selector(|| "ag-edge-switch-reverse".to_string())
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(rev_col.alpha(0.14))
                                    .border_1()
                                    .border_color(rev_col.alpha(0.45))
                                    .cursor_pointer()
                                    .hover(move |st| st.bg(rev_col.alpha(0.24)))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rev_col)
                                    .tooltip(tooltip_for("Inspect reverse direction messages"))
                                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                        cx.stop_propagation();
                                        write_selected_edge(Some(rev_sel.clone()));
                                        cx.notify();
                                    }))
                                    .child(format!("⇄ {}", rev_label)),
                            )
                        }),
                )
                .child(msg_list);

            // Footer quick-open actions
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .child(popover_btn(
                        "graph-edge-open-from",
                        "arrow-up-right",
                        "Open Sender",
                        "Open sender session in main pane",
                        false,
                        p,
                        cx,
                        open_node_action(from_slot, from_path, false),
                    ))
                    .child(popover_btn(
                        "graph-edge-open-to",
                        "arrow-up-right",
                        "Open Receiver",
                        "Open receiver session in main pane",
                        true,
                        p,
                        cx,
                        open_node_action(to_slot, to_path, false),
                    )),
            );

            Some(card.into_any_element())
        }
        EdgeSelection::Spawn {
            parent_key,
            child_key,
            ..
        } => {
            let par_idx = nodes.iter().position(|n| n.key == *parent_key)?;
            let ch_idx = nodes.iter().position(|n| n.key == *child_key)?;
            let par_node = &nodes[par_idx];
            let ch_node = &nodes[ch_idx];
            let task_text = spawn_tasks
                .get(&(par_idx, ch_idx))
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!ch_node.card.summary.trim().is_empty()).then(|| ch_node.card.summary.clone()));

            let send_edge = message_edges
                .iter()
                .find(|e| e.from_idx == par_idx && e.to_idx == ch_idx);
            let recv_edge = message_edges
                .iter()
                .find(|e| e.from_idx == ch_idx && e.to_idx == par_idx);

            let par_slot = par_node.slot_idx;
            let ch_slot = ch_node.slot_idx;
            let par_path = par_node.session_path.clone();
            let ch_path = ch_node.session_path.clone();
            let ch_path_split = ch_node.session_path.clone();
            let status_dot = status_color(p, &ch_node.card.status);
            let status_txt = status_word(&ch_node.card.status);

            let mut card = div()
                .id("agent-graph-edge-popover")
                .debug_selector(|| "agent-graph-edge-popover".to_string())
                .absolute()
                .left(px(12.0))
                .bottom(px(52.0))
                .w(px(pop_w))
                .rounded(px(8.0))
                .bg(bg_elevated.alpha(0.97))
                .border_1()
                .border_color(border_strong)
                .shadow_lg()
                .p(px(11.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, |_ev, _w, cx| {
                    cx.stop_propagation();
                })
                .on_scroll(|_ev, _w, cx: &mut gpui_kit::App| {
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
                        .gap(px(6.0))
                        .child(icon("git-fork", 13.0, text_secondary))
                        .child(
                            div()
                                .px(px(5.5))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(bg_card)
                                .border_1()
                                .border_color(border_sub)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(text_secondary)
                                .child("Spawn"),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(text_primary)
                                .child(format!("{} → {}", par_node.card.name, ch_node.card.name)),
                        )
                        .child(
                            div()
                                .id("ag-edge-pop-close")
                                .w(px(22.0))
                                .h(px(22.0))
                                .rounded(px(5.0))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |st| st.bg(hover_bg))
                                .tooltip(tooltip_for("Close edge details"))
                                .on_click(cx.listener(|_this, _ev, _w, cx| {
                                    cx.stop_propagation();
                                    write_selected_edge(None);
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
                        .gap(px(8.0))
                        .child(div().w(px(6.5)).h(px(6.5)).rounded_full().bg(status_dot))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(text_secondary)
                                .child(format!("Child: {} · {}", status_txt, short_model_name(&ch_node.card.model))),
                        ),
                );

            if let Some(task) = task_text {
                let copy_task = task.clone();
                card = card.child(
                    div()
                        .w_full()
                        .rounded(px(6.0))
                        .bg(bg_card.alpha(0.9))
                        .border_1()
                        .border_color(border_sub)
                        .p(px(7.0))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(text_muted)
                                        .child("Spawn Task"),
                                )
                                .child(
                                    div()
                                        .id("ag-spawn-task-copy")
                                        .w(px(20.0))
                                        .h(px(20.0))
                                        .rounded(px(4.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(move |st| st.bg(hover_bg))
                                        .tooltip(tooltip_for("Copy spawn task"))
                                        .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy_task.clone()));
                                        }))
                                        .child(icon("copy", 11.0, text_muted)),
                                ),
                        )
                        .child(
                            div()
                                .id("ag-spawn-task-scroll")
                                .w_full()
                                .max_h(px(140.0))
                                .overflow_y_scroll()
                                .text_size(px(10.5))
                                .text_color(text_primary)
                                .child(task),
                        ),
                );
            }

            if send_edge.is_some() || recv_edge.is_some() {
                let mut msg_row = div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0));
                if let Some(se) = send_edge {
                    let sel = EdgeSelection::Message {
                        key: se.key.clone(),
                        from_key: se.from_key.clone(),
                        to_key: se.to_key.clone(),
                    };
                    msg_row = msg_row.child(
                        div()
                            .id("ag-spawn-jump-send")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .bg(send_col.alpha(0.16))
                            .border_1()
                            .border_color(send_col.alpha(0.45))
                            .cursor_pointer()
                            .hover(move |st| st.bg(send_col.alpha(0.26)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(send_col)
                            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                cx.stop_propagation();
                                write_selected_edge(Some(sel.clone()));
                                cx.notify();
                            }))
                            .child(icon("send", 10.5, send_col))
                            .child(format!("Sent ({})", se.total_count)),
                    );
                }
                if let Some(re) = recv_edge {
                    let sel = EdgeSelection::Message {
                        key: re.key.clone(),
                        from_key: re.from_key.clone(),
                        to_key: re.to_key.clone(),
                    };
                    msg_row = msg_row.child(
                        div()
                            .id("ag-spawn-jump-recv")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .bg(recv_col.alpha(0.16))
                            .border_1()
                            .border_color(recv_col.alpha(0.45))
                            .cursor_pointer()
                            .hover(move |st| st.bg(recv_col.alpha(0.26)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(recv_col)
                            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                cx.stop_propagation();
                                write_selected_edge(Some(sel.clone()));
                                cx.notify();
                            }))
                            .child(icon("mail", 10.5, recv_col))
                            .child(format!("Received ({})", re.total_count)),
                    );
                }
                card = card.child(msg_row);
            }

            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .child(popover_btn(
                        "graph-spawn-open-parent",
                        "arrow-up-right",
                        "Parent",
                        "Focus parent session",
                        false,
                        p,
                        cx,
                        open_node_action(par_slot, par_path, false),
                    ))
                    .child(popover_btn(
                        "graph-spawn-open-child",
                        "arrow-up-right",
                        "Child",
                        "Focus child session",
                        true,
                        p,
                        cx,
                        open_node_action(ch_slot, ch_path, false),
                    ))
                    .child(popover_btn(
                        "graph-spawn-split-child",
                        "split-right",
                        "Beside",
                        "Open child session beside current pane",
                        false,
                        p,
                        cx,
                        open_node_action(ch_slot, ch_path_split, true),
                    )),
            );

            Some(card.into_any_element())
        }
    }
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



#[allow(clippy::too_many_arguments)]
fn render_simple_node_card(
    node: &GraphNode,
    local_idx: usize,
    cur_scope_tag: u64,
    is_being_dragged: bool,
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
    let border_col = if selected || is_being_dragged { p.c(&p.accent) } else { p.c(&p.border_subtle) };
    let dot_col = status_color(p, &node.card.status);
    let name = node.card.name.chars().take(20).collect::<String>();
    let element_id = node.element_id.clone();
    let sel_key = node.key.clone();
    let drag_key = node.key.clone();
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
        .bg(if is_being_dragged { p.c(&p.bg_elevated) } else { p.c(&p.bg_card) })
        .border_1()
        .border_color(border_col)
        .when(is_being_dragged, |d| d.cursor_grabbing())
        .when(!is_being_dragged, |d| d.cursor_grab())
        .flex()
        .flex_col()
        .justify_center()
        .items_center()
        .on_mouse_down(MouseButton::Left, cx.listener(move |_this, ev: &gpui_kit::MouseDownEvent, _w, cx| {
            cx.stop_propagation();
            if ev.click_count < 2 {
                start_node_drag(
                    cur_scope_tag,
                    drag_key.clone(),
                    local_idx,
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    x,
                    y,
                );
            } else {
                VIEW_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    st.suppress_next_node_click = false;
                    st.dragging_node = None;
                });
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(move |_this, _ev: &gpui_kit::MouseUpEvent, _w, cx| {
            let (was_node, moved) = VIEW_STATE.with(|cell| finish_node_drag(&mut cell.borrow_mut()));
            if was_node && moved {
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |this, ev: &gpui_kit::ClickEvent, _w, cx| {
            cx.stop_propagation();
            if take_suppress_next_node_click() {
                return;
            }
            if ev.click_count() >= 2 {
                write_selected(None);
                write_selected_edge(None);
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
            let msg_epoch = graph_messages::message_scan_epoch();
            let msg_changed = LAST_SEEN_MSG_EPOCH.with(|c| {
                if c.get() != msg_epoch {
                    c.set(msg_epoch);
                    true
                } else {
                    false
                }
            });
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
                    if changed || msg_changed {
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

    /// O(1) token lookup dedup; returns pool index (existing or newly inserted),
    /// enriching existing nodes with any missing session_path / IDs / parent_refs.
    fn push_dedup(&mut self, node: GraphNode) -> usize {
        if let Some(existing) = node.matches_tokens(&self.tokens) {
            let dst = &mut self.nodes[existing];
            if dst.session_path.is_empty() && !node.session_path.is_empty() {
                dst.session_path = node.session_path;
            }
            if dst.active_id.is_empty() && !node.active_id.is_empty() {
                dst.active_id = node.active_id;
            }
            if dst.session_id.is_empty() && !node.session_id.is_empty() {
                dst.session_id = node.session_id;
            }
            for pr in node.parent_refs {
                if !dst.parent_refs.contains(&pr) {
                    dst.parent_refs.push(pr);
                }
            }
            dst.index_tokens(&mut self.tokens, existing);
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
                write_selected_edge(None);
                VIEW_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    st.fit_pending = true;
                    st.dragging = false;
                    st.drag_moved = false;
                    st.dragging_node = None;
                    st.hovered_edge = None;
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


#[derive(Clone, Debug)]
enum HitEdgeKind {
    Spawn,
    Message {
        visual_kind: EdgeDirectionRole,
        has_reverse: bool,
        has_spawn_between: bool,
    },
}

#[derive(Clone, Debug)]
struct HitEdgeEntry {
    selection: EdgeSelection,
    src_idx: usize,
    dst_idx: usize,
    kind: HitEdgeKind,
}

fn push_bezier_with_arrow(pb: &mut gpui_kit::PathBuilder, bz: &CubicBezier, arrow_sz: f32) {
    pb.move_to(point(px(bz.p0.0), px(bz.p0.1)));
    pb.cubic_bezier_to(
        point(px(bz.p3.0), px(bz.p3.1)),
        point(px(bz.p1.0), px(bz.p1.1)),
        point(px(bz.p2.0), px(bz.p2.1)),
    );
    let (tip, left, right) = bz.arrowhead_points(arrow_sz);
    pb.move_to(point(px(left.0), px(left.1)));
    pb.line_to(point(px(tip.0), px(tip.1)));
    pb.line_to(point(px(right.0), px(right.1)));
}

fn hit_test_edges_screen(
    hit_edges: &[HitEdgeEntry],
    positions: &[(f32, f32)],
    sx: f32,
    sy: f32,
    ox: f32,
    oy: f32,
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
) -> Option<EdgeSelection> {
    if !sx.is_finite() || !sy.is_finite() || !zoom.is_finite() || zoom <= 0.0 {
        return None;
    }
    let screen = |wx: f32, wy: f32| -> (f32, f32) {
        (ox + pan_x + wx * zoom, oy + pan_y + wy * zoom)
    };
    let mut best_msg: Option<(f32, &EdgeSelection)> = None;
    let mut best_spawn: Option<(f32, &EdgeSelection)> = None;

    for e in hit_edges {
        let (Some(&sp), Some(&dp)) = (positions.get(e.src_idx), positions.get(e.dst_idx)) else {
            continue;
        };
        let world_bz = match e.kind {
            HitEdgeKind::Spawn => route_spawn_bezier(sp, dp, NODE_W, NODE_H),
            HitEdgeKind::Message {
                visual_kind,
                has_reverse,
                has_spawn_between,
            } => route_message_bezier(sp, dp, NODE_W, NODE_H, visual_kind, has_reverse, has_spawn_between),
        };
        let scr_bz = world_bz.map_points(&screen);
        let dist = scr_bz.distance_to_point(sx, sy);
        match e.kind {
            HitEdgeKind::Message { .. } => {
                if dist <= EDGE_HIT_MSG_PX && best_msg.map(|(bd, _)| dist < bd).unwrap_or(true) {
                    best_msg = Some((dist, &e.selection));
                }
            }
            HitEdgeKind::Spawn => {
                if dist <= EDGE_HIT_SPAWN_PX && best_spawn.map(|(bd, _)| dist < bd).unwrap_or(true) {
                    best_spawn = Some((dist, &e.selection));
                }
            }
        }
    }

    best_msg
        .or(best_spawn)
        .map(|(_, sel)| sel.clone())
}

fn hit_test_node_rects(positions: &[(f32, f32)], wx: f32, wy: f32) -> Option<usize> {
    if !wx.is_finite() || !wy.is_finite() {
        return None;
    }
    for (i, &(x, y)) in positions.iter().enumerate().rev() {
        if wx >= x && wx <= x + NODE_W && wy >= y && wy <= y + NODE_H {
            return Some(i);
        }
    }
    None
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
    let cur_scope_tag = scope_tag(scope);
    let inv_target = match scope {
        GraphScope::All => InventoryTarget::All,
        _ => InventoryTarget::Workspace,
    };
    // Trigger background fetch without ever blocking the UI thread. Poller (2s) + this trigger
    // ensure inventory arrives even immediately after clicking the Graph tab or switching scope.
    request_graph_inventory(app, inv_target, false);

    let (nodes, parents, layout_arc, workspace_label, workspace_full_path, _picked_anchor) =
        merge_and_layout(app, agent_idx, scope);

    let node_count = nodes.len();

    // Kick off non-blocking background JSONL message scan for nodes in the current scope (cached by len+mtime).
    let scan_paths: Vec<String> = nodes
        .iter()
        .filter(|n| !n.session_path.is_empty())
        .map(|n| n.session_path.clone())
        .collect();
    let _ = graph_messages::request_background_message_scan(scan_paths);

    // Overlay per-scope user-dragged manual positions onto auto-layout positions.
    // While not actively dragging, enforce non-overlap treating manual positions as pinned so
    // newly spawned/arrived nodes never collide with user-arranged nodes.
    let (mut effective_positions, has_manual_positions, dragging_node_key, show_message_edges, hovered_edge_now) =
        VIEW_STATE.with(|cell| {
            let st = cell.borrow();
            let manual_map = st.manual_positions.get(&cur_scope_tag);
            let mut pos = layout_arc.positions.clone();
            let mut pinned = vec![false; pos.len()];
            let mut any_manual = false;
            if let Some(mm) = manual_map {
                for (i, node) in nodes.iter().enumerate() {
                    if let Some(&(mx, my)) = mm.get(&node.key) {
                        if mx.is_finite() && my.is_finite() && i < pos.len() {
                            pos[i] = (mx, my);
                            pinned[i] = true;
                            any_manual = true;
                        }
                    }
                }
            }
            let drag_key = st
                .dragging_node
                .as_ref()
                .filter(|d| d.moved)
                .map(|d| d.node_key.clone());
            if any_manual && st.dragging_node.is_none() {
                enforce_no_overlaps(&mut pos, Some(&pinned), NODE_W, NODE_H, 16.0, 16.0);
            }
            (pos, any_manual, drag_key, st.show_message_edges, st.hovered_edge.clone())
        });

    let selected_key = read_selected();
    let selected_local: Option<usize> = selected_key
        .as_ref()
        .and_then(|sk| layout_arc.keys.iter().position(|k| k == sk));
    let focus_slot = if app.sessions.is_empty() { 0 } else { app.focus_agent_idx.min(app.sessions.len() - 1) };
    let focus_idx = nodes.iter().position(|n| n.slot_idx == Some(focus_slot)).unwrap_or(0);

    // Layout / fit state update (short scoped borrow). Auto-fit ONLY when content fingerprint changes.
    let (pan_x, pan_y, zoom) = VIEW_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let sig_changed = st.layout_fingerprint != layout_arc.fingerprint || st.positions.len() != effective_positions.len();
        if sig_changed {
            st.positions = effective_positions.clone();
            st.signature = format!("{}:{}", scope.label(), layout_arc.fingerprint);
            st.layout_fingerprint = layout_arc.fingerprint;
            st.fit_pending = true;
        } else if st.dragging_node.is_none() {
            st.positions = effective_positions.clone();
        } else if st.positions.len() == effective_positions.len() {
            // While dragging, mirror live cursor-updated positions back into `effective_positions`.
            effective_positions = st.positions.clone();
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

    let positions = &effective_positions;

    // Quadtree viewport culling in world coordinates + manual-position visibility union so dragged
    // nodes never disappear when moved outside their original quadtree cell.
    let zoom = sanitize_zoom(zoom);
    let vp_w = VIEW_STATE.with(|c| c.borrow().viewport_w);
    let vp_h = VIEW_STATE.with(|c| c.borrow().viewport_h);
    let world_rect = world_viewport_rect(pan_x, pan_y, vp_w, vp_h, zoom);
    let visible_indices: Vec<usize> = if layout_arc.quadtree.is_empty() {
        (0..node_count).collect()
    } else if has_manual_positions {
        // Check effective positions directly for manual overrides while keeping fast quadtree culling.
        let mut vis_set = vec![false; node_count];
        for vi in layout_arc.quadtree.visible_indices(&layout_arc.positions, &world_rect, NODE_W, NODE_H) {
            if vi < node_count {
                let (px_e, py_e) = positions[vi];
                let r = RectF { x: px_e, y: py_e, w: NODE_W, h: NODE_H };
                if r.intersects(&world_rect) {
                    vis_set[vi] = true;
                }
            }
        }
        for (i, &(px_e, py_e)) in positions.iter().enumerate() {
            if !vis_set[i] {
                let r = RectF { x: px_e, y: py_e, w: NODE_W, h: NODE_H };
                if r.intersects(&world_rect) {
                    vis_set[i] = true;
                }
            }
        }
        (0..node_count).filter(|&i| vis_set[i]).collect()
    } else {
        layout_arc.quadtree.visible_indices(positions, &world_rect, NODE_W, NODE_H)
    };
    let visible_count = visible_indices.len();
    let lod = choose_lod(zoom, visible_count);

    // Build real inter-agent message edges (Send & Receive) + spawn task metadata.
    let node_refs: Vec<GraphNodeRef<'_>> = nodes
        .iter()
        .map(|n| GraphNodeRef {
            key: &n.key,
            name: &n.card.name,
            active_id: &n.active_id,
            session_id: &n.session_id,
            session_path: &n.session_path,
            slot_idx: n.slot_idx,
        })
        .collect();
    let edge_meta = build_graph_edge_metadata(&node_refs, &parents, &app.sessions, selected_local, focus_idx);
    let total_msg_edge_count = edge_meta.message_edges.len();

    let selected_edge = read_selected_edge();

    let p_bg = p.c(&p.bg_base);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);
    let border_sub = p.c(&p.border_subtle);
    let send_col = edge_send_color(p);
    let recv_col = edge_receive_color(p);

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
    let edge_world_rect = world_rect;

    let mut spawn_pair_set: HashSet<(usize, usize)> = HashSet::with_capacity(layout_arc.edges.len() * 2);
    for &(par, ch) in &layout_arc.edges {
        spawn_pair_set.insert((par, ch));
        spawn_pair_set.insert((ch, par));
    }

    let edges_normal: Vec<(usize, usize)> = layout_arc
        .edges
        .iter()
        .copied()
        .filter(|&(par, ch)| {
            if !visible_flag[par] && !visible_flag[ch] {
                return false;
            }
            let (px1, py1) = positions[par];
            let (cx1, cy1) = positions[ch];
            let bx = RectF {
                x: px1.min(cx1),
                y: py1.min(cy1),
                w: (px1 - cx1).abs() + NODE_W,
                h: (py1 - cy1).abs() + NODE_H,
            };
            bx.intersects(&edge_world_rect)
        })
        .collect();

    let visible_msg_edges: Vec<GraphMessageEdge> = if show_message_edges {
        edge_meta
            .message_edges
            .iter()
            .filter(|e| {
                if !visible_flag[e.from_idx] && !visible_flag[e.to_idx] {
                    return false;
                }
                let (x1, y1) = positions[e.from_idx];
                let (x2, y2) = positions[e.to_idx];
                let margin = 120.0;
                let bx = RectF {
                    x: x1.min(x2) - margin,
                    y: y1.min(y2) - margin,
                    w: (x1 - x2).abs() + NODE_W + margin * 2.0,
                    h: (y1 - y2).abs() + NODE_H + margin * 2.0,
                };
                bx.intersects(&edge_world_rect)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    let msg_pair_set: HashSet<(usize, usize)> = visible_msg_edges
        .iter()
        .flat_map(|e| [(e.from_idx, e.to_idx), (e.to_idx, e.from_idx)])
        .collect();

    let sibling_bridges: Vec<(usize, usize)> = layout_arc
        .sibling_bridges
        .iter()
        .copied()
        .filter(|&(a, b)| (visible_flag[a] || visible_flag[b]) && !msg_pair_set.contains(&(a, b)))
        .collect();

    // Shared edge list for exact curve hover & click hit-testing.
    let mut hit_entries: Vec<HitEdgeEntry> = Vec::with_capacity(visible_msg_edges.len() + edges_normal.len());
    for e in &visible_msg_edges {
        hit_entries.push(HitEdgeEntry {
            selection: EdgeSelection::Message {
                key: e.key.clone(),
                from_key: e.from_key.clone(),
                to_key: e.to_key.clone(),
            },
            src_idx: e.from_idx,
            dst_idx: e.to_idx,
            kind: HitEdgeKind::Message {
                visual_kind: e.visual_kind,
                has_reverse: e.has_reverse,
                has_spawn_between: spawn_pair_set.contains(&(e.from_idx, e.to_idx)),
            },
        });
    }
    for &(par, ch) in &edges_normal {
        let pkey = nodes[par].key.clone();
        let ckey = nodes[ch].key.clone();
        let skey = format!("spawn:{}->{}", pkey, ckey);
        hit_entries.push(HitEdgeEntry {
            selection: EdgeSelection::Spawn {
                key: skey,
                parent_key: pkey,
                child_key: ckey,
            },
            src_idx: par,
            dst_idx: ch,
            kind: HitEdgeKind::Spawn,
        });
    }
    let hit_edges_arc = Arc::new(hit_entries);

    // Paint data cloned cheaply for the GPUI canvas closure.
    #[derive(Clone)]
    struct PaintMsgEdge {
        key: String,
        from_idx: usize,
        to_idx: usize,
        visual_kind: EdgeDirectionRole,
        has_reverse: bool,
        has_spawn_between: bool,
        queued_only: bool,
    }
    let paint_msg_edges: Vec<PaintMsgEdge> = visible_msg_edges
        .iter()
        .map(|e| PaintMsgEdge {
            key: e.key.clone(),
            from_idx: e.from_idx,
            to_idx: e.to_idx,
            visual_kind: e.visual_kind,
            has_reverse: e.has_reverse,
            has_spawn_between: spawn_pair_set.contains(&(e.from_idx, e.to_idx)),
            queued_only: e.delivered_count == 0 && e.queued_count > 0,
        })
        .collect();
    let paint_spawn_keys: Vec<(usize, usize, String)> = edges_normal
        .iter()
        .map(|&(par, ch)| (par, ch, format!("spawn:{}->{}", nodes[par].key, nodes[ch].key)))
        .collect();

    let positions_fallback = positions.clone();
    let focus_key_for_paint = selected_local.or(Some(focus_idx));
    let selected_local_for_paint = selected_local;
    let selected_edge_key_for_paint = selected_edge.as_ref().map(|e| e.key().to_string());
    let hovered_edge_key_for_paint = hovered_edge_now.as_ref().map(|e| e.key().to_string());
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
            // Read live pan/zoom/positions directly from VIEW_STATE so dragged nodes update edges at 60fps.
            let (vp_pan_x, vp_pan_y, vp_zoom, live_positions) = VIEW_STATE.with(|cell| {
                let st = cell.borrow();
                let pos = if st.positions.len() == positions_fallback.len() {
                    st.positions.clone()
                } else {
                    positions_fallback.clone()
                };
                (st.pan_x, st.pan_y, sanitize_zoom(st.zoom), pos)
            });
            let origin_x = f32::from(b.origin.x);
            let origin_y = f32::from(b.origin.y);
            let screen = |x: f32, y: f32| -> (f32, f32) {
                (origin_x + vp_pan_x + x * vp_zoom, origin_y + vp_pan_y + y * vp_zoom)
            };

            // 1. Sibling bridges (muted dashed arcs between adjacent siblings without direct message edges).
            if !sibling_bridges.is_empty() {
                let dash_w = (1.0 * vp_zoom).max(0.7);
                let mut pb = gpui_kit::PathBuilder::stroke(px(dash_w))
                    .dash_array(&[px((4.0 * vp_zoom).max(2.0)), px((4.0 * vp_zoom).max(2.0))]);
                for &(a, bidx) in &sibling_bridges {
                    let (ax, ay) = live_positions[a];
                    let (bx, by) = live_positions[bidx];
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
                    window.paint_path(path, p_edges.c(&p_edges.sibling).alpha(0.32));
                }
            }

            // 2. Parent -> Child Spawn edges (dynamic ports when dragged, batched by normal / active / highlighted).
            let normal_col = p_edges.c(&p_edges.border_strong).alpha(0.72);
            let stroke_w = (1.2 * vp_zoom).max(0.8);
            let arrow_sz = (5.2 * vp_zoom).clamp(2.8, 7.0);
            let mut pb_normal = gpui_kit::PathBuilder::stroke(px(stroke_w));
            let mut pb_active = gpui_kit::PathBuilder::stroke(px((stroke_w * 1.45).max(1.1)));
            let mut pb_spawn_glow = gpui_kit::PathBuilder::stroke(px((stroke_w * 3.4).max(3.0)));
            let mut any_normal = false;
            let mut any_active = false;
            let mut any_spawn_glow = false;

            for (par, ch, skey) in &paint_spawn_keys {
                let bz = route_spawn_bezier(live_positions[*par], live_positions[*ch], NODE_W, NODE_H)
                    .map_points(&screen);
                let is_sel_or_hov = selected_edge_key_for_paint.as_deref() == Some(skey.as_str())
                    || hovered_edge_key_for_paint.as_deref() == Some(skey.as_str());
                let is_active = is_sel_or_hov
                    || focus_key_for_paint == Some(*ch)
                    || selected_local_for_paint == Some(*par)
                    || selected_local_for_paint == Some(*ch);
                if is_sel_or_hov {
                    pb_spawn_glow.move_to(point(px(bz.p0.0), px(bz.p0.1)));
                    pb_spawn_glow.cubic_bezier_to(
                        point(px(bz.p3.0), px(bz.p3.1)),
                        point(px(bz.p1.0), px(bz.p1.1)),
                        point(px(bz.p2.0), px(bz.p2.1)),
                    );
                    any_spawn_glow = true;
                }
                if is_active {
                    push_bezier_with_arrow(&mut pb_active, &bz, arrow_sz);
                    any_active = true;
                } else {
                    push_bezier_with_arrow(&mut pb_normal, &bz, arrow_sz);
                    any_normal = true;
                }
            }
            if any_normal {
                if let Ok(path) = pb_normal.build() {
                    window.paint_path(path, normal_col);
                }
            }
            if any_spawn_glow {
                if let Ok(path) = pb_spawn_glow.build() {
                    window.paint_path(path, accent.alpha(0.22));
                }
            }
            if any_active {
                if let Ok(path) = pb_active.build() {
                    window.paint_path(path, accent.alpha(0.88));
                }
            }

            // 3. Inter-agent Message edges: Send (violet, upper arc) & Receive (emerald green, lower arc).
            if !paint_msg_edges.is_empty() {
                let msg_w = (1.65 * vp_zoom).clamp(1.1, 2.8);
                let msg_w_hi = (2.35 * vp_zoom).clamp(1.6, 3.8);
                let msg_w_glow = (msg_w_hi * 2.7).max(4.5);
                let msg_arrow = (6.5 * vp_zoom).clamp(3.6, 8.5);
                let dash_on = px((5.5 * vp_zoom).max(3.0));
                let dash_off = px((3.5 * vp_zoom).max(2.0));

                let mut pb_send = gpui_kit::PathBuilder::stroke(px(msg_w));
                let mut pb_send_q = gpui_kit::PathBuilder::stroke(px(msg_w)).dash_array(&[dash_on, dash_off]);
                let mut pb_send_hi = gpui_kit::PathBuilder::stroke(px(msg_w_hi));
                let mut pb_send_glow = gpui_kit::PathBuilder::stroke(px(msg_w_glow));

                let mut pb_recv = gpui_kit::PathBuilder::stroke(px(msg_w));
                let mut pb_recv_q = gpui_kit::PathBuilder::stroke(px(msg_w)).dash_array(&[dash_on, dash_off]);
                let mut pb_recv_hi = gpui_kit::PathBuilder::stroke(px(msg_w_hi));
                let mut pb_recv_glow = gpui_kit::PathBuilder::stroke(px(msg_w_glow));

                let (mut any_s, mut any_sq, mut any_shi, mut any_sglow) = (false, false, false, false);
                let (mut any_r, mut any_rq, mut any_rhi, mut any_rglow) = (false, false, false, false);

                for e in &paint_msg_edges {
                    let bz = route_message_bezier(
                        live_positions[e.from_idx],
                        live_positions[e.to_idx],
                        NODE_W,
                        NODE_H,
                        e.visual_kind,
                        e.has_reverse,
                        e.has_spawn_between,
                    )
                    .map_points(&screen);
                    let is_sel = selected_edge_key_for_paint.as_deref() == Some(e.key.as_str());
                    let is_hov = hovered_edge_key_for_paint.as_deref() == Some(e.key.as_str());
                    let is_node_hi = selected_local_for_paint == Some(e.from_idx)
                        || selected_local_for_paint == Some(e.to_idx);
                    match e.visual_kind {
                        EdgeDirectionRole::Send => {
                            if is_sel || is_hov {
                                pb_send_glow.move_to(point(px(bz.p0.0), px(bz.p0.1)));
                                pb_send_glow.cubic_bezier_to(
                                    point(px(bz.p3.0), px(bz.p3.1)),
                                    point(px(bz.p1.0), px(bz.p1.1)),
                                    point(px(bz.p2.0), px(bz.p2.1)),
                                );
                                any_sglow = true;
                                push_bezier_with_arrow(&mut pb_send_hi, &bz, msg_arrow * 1.12);
                                any_shi = true;
                            } else if is_node_hi {
                                push_bezier_with_arrow(&mut pb_send_hi, &bz, msg_arrow);
                                any_shi = true;
                            } else if e.queued_only {
                                push_bezier_with_arrow(&mut pb_send_q, &bz, msg_arrow);
                                any_sq = true;
                            } else {
                                push_bezier_with_arrow(&mut pb_send, &bz, msg_arrow);
                                any_s = true;
                            }
                        }
                        EdgeDirectionRole::Receive => {
                            if is_sel || is_hov {
                                pb_recv_glow.move_to(point(px(bz.p0.0), px(bz.p0.1)));
                                pb_recv_glow.cubic_bezier_to(
                                    point(px(bz.p3.0), px(bz.p3.1)),
                                    point(px(bz.p1.0), px(bz.p1.1)),
                                    point(px(bz.p2.0), px(bz.p2.1)),
                                );
                                any_rglow = true;
                                push_bezier_with_arrow(&mut pb_recv_hi, &bz, msg_arrow * 1.12);
                                any_rhi = true;
                            } else if is_node_hi {
                                push_bezier_with_arrow(&mut pb_recv_hi, &bz, msg_arrow);
                                any_rhi = true;
                            } else if e.queued_only {
                                push_bezier_with_arrow(&mut pb_recv_q, &bz, msg_arrow);
                                any_rq = true;
                            } else {
                                push_bezier_with_arrow(&mut pb_recv, &bz, msg_arrow);
                                any_r = true;
                            }
                        }
                    }
                }

                if any_sglow {
                    if let Ok(path) = pb_send_glow.build() {
                        window.paint_path(path, send_col.alpha(0.24));
                    }
                }
                if any_rglow {
                    if let Ok(path) = pb_recv_glow.build() {
                        window.paint_path(path, recv_col.alpha(0.24));
                    }
                }
                if any_s {
                    if let Ok(path) = pb_send.build() {
                        window.paint_path(path, send_col.alpha(0.84));
                    }
                }
                if any_sq {
                    if let Ok(path) = pb_send_q.build() {
                        window.paint_path(path, send_col.alpha(0.74));
                    }
                }
                if any_r {
                    if let Ok(path) = pb_recv.build() {
                        window.paint_path(path, recv_col.alpha(0.84));
                    }
                }
                if any_rq {
                    if let Ok(path) = pb_recv_q.build() {
                        window.paint_path(path, recv_col.alpha(0.74));
                    }
                }
                if any_shi {
                    if let Ok(path) = pb_send_hi.build() {
                        window.paint_path(path, send_col.alpha(0.98));
                    }
                }
                if any_rhi {
                    if let Ok(path) = pb_recv_hi.build() {
                        window.paint_path(path, recv_col.alpha(0.98));
                    }
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .w_full()
    .h_full();

    let (is_dragging_now, is_hovering_edge_now) = VIEW_STATE.with(|cell| {
        let st = cell.borrow();
        (st.dragging || st.dragging_node.as_ref().map(|d| d.moved).unwrap_or(false), st.hovered_edge.is_some())
    });

    let hit_edges_move = Arc::clone(&hit_edges_arc);
    let hit_edges_up = Arc::clone(&hit_edges_arc);
    let keys_for_batch_down: Option<Arc<Vec<String>>> = match lod {
        RenderLod::BatchRects => Some(Arc::new(layout_arc.keys.clone())),
        _ => None,
    };
    let keys_for_batch_up = keys_for_batch_down.clone();

    let viewport = div()
        .id(SharedString::from(format!("agent-graph-viewport-{}", agent_idx)))
        .relative()
        .w_full()
        .h_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(p_bg)
        .when(is_dragging_now, |d| d.cursor_grabbing())
        .when(!is_dragging_now && is_hovering_edge_now, |d| d.cursor_pointer())
        .when(!is_dragging_now && !is_hovering_edge_now, |d| d.cursor_grab())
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
            let mx = f32::from(ev.position.x);
            let my = f32::from(ev.position.y);
            // In BatchRects mode, allow dragging any node tile directly from the viewport.
            if ev.click_count < 2 {
                if let Some(ref batch_keys) = keys_for_batch_down {
                    let hit_node = VIEW_STATE.with(|cell| {
                        let st = cell.borrow();
                        let (wx, wy) = screen_to_world_point(mx, my, st.origin_x, st.origin_y, st.pan_x, st.pan_y, st.zoom)?;
                        let ni = hit_test_node_rects(&st.positions, wx, wy)?;
                        let k = batch_keys.get(ni)?.clone();
                        let (nx, ny) = st.positions[ni];
                        Some((ni, k, nx, ny))
                    });
                    if let Some((ni, k, nx, ny)) = hit_node {
                        start_node_drag(cur_scope_tag, k, ni, mx, my, nx, ny);
                        cx.stop_propagation();
                        return;
                    }
                }
            }
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if ev.click_count >= 2 {
                    st.dragging = false;
                    st.drag_moved = false;
                    st.dragging_node = None;
                    st.fit_pending = true;
                    if st.viewport_measured || st.positions.is_empty() {
                        apply_fit(&mut st);
                        st.fit_pending = false;
                    }
                    write_selected(None);
                    write_selected_edge(None);
                    cx.notify();
                    return;
                }
                st.dragging = true;
                st.drag_moved = false;
                st.dragging_node = None;
                st.suppress_next_node_click = false;
                st.last_mx = mx;
                st.last_my = my;
            });
            cx.stop_propagation();
            cx.notify();
        }))
        .on_mouse_move(cx.listener(move |_this, ev: &gpui_kit::MouseMoveEvent, _w, cx| {
            let mx = f32::from(ev.position.x);
            let my = f32::from(ev.position.y);
            let mut changed = false;
            VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if st.dragging_node.is_some() {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        let (_, moved) = finish_node_drag(&mut st);
                        changed = moved;
                    } else if step_node_drag(&mut st, mx, my) {
                        st.hovered_edge = None;
                        changed = true;
                    }
                    return;
                }
                if st.dragging {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        st.dragging = false;
                        changed = true;
                        return;
                    }
                    let dx = mx - st.last_mx;
                    let dy = my - st.last_my;
                    if dx.is_finite() && dy.is_finite() && (dx.abs() > 0.5 || dy.abs() > 0.5) {
                        st.pan_x += dx;
                        st.pan_y += dy;
                        st.last_mx = mx;
                        st.last_my = my;
                        st.drag_moved = true;
                        st.hovered_edge = None;
                        changed = true;
                    }
                    return;
                }
                // Hover hit-testing for clickable edges (only notifies when hovered edge changes).
                let next_hov = if hit_edges_move.is_empty() {
                    None
                } else {
                    hit_test_edges_screen(
                        &hit_edges_move,
                        &st.positions,
                        mx,
                        my,
                        st.origin_x,
                        st.origin_y,
                        st.pan_x,
                        st.pan_y,
                        sanitize_zoom(st.zoom),
                    )
                };
                if st.hovered_edge != next_hov {
                    st.hovered_edge = next_hov;
                    changed = true;
                }
            });
            if changed {
                cx.notify();
            }
        }))
        .on_mouse_up(MouseButton::Left, cx.listener(move |_this, ev: &gpui_kit::MouseUpEvent, _w, cx| {
            let mx = f32::from(ev.position.x);
            let my = f32::from(ev.position.y);
            let (was_node_drag, node_moved, was_pan_drag, ox, oy, px_v, py_v, z_v, pos_snap) =
                VIEW_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    let (wn, nm) = finish_node_drag(&mut st);
                    let wd = st.drag_moved;
                    st.drag_moved = false;
                    st.dragging = false;
                    (wn, nm, wd, st.origin_x, st.origin_y, st.pan_x, st.pan_y, sanitize_zoom(st.zoom), st.positions.clone())
                });

            if was_node_drag {
                if node_moved {
                    cx.notify();
                    return;
                }
                // BatchRects single click on a node without moving selects that node.
                if let Some(ref batch_keys) = keys_for_batch_up {
                    if let Some((wx, wy)) = screen_to_world_point(mx, my, ox, oy, px_v, py_v, z_v) {
                        if let Some(ni) = hit_test_node_rects(&pos_snap, wx, wy) {
                            if let Some(k) = batch_keys.get(ni) {
                                write_selected(Some(k.clone()));
                                cx.notify();
                                return;
                            }
                        }
                    }
                }
                return;
            }

            if !was_pan_drag {
                // 1. BatchRects node hit-test
                if let Some(ref batch_keys) = keys_for_batch_up {
                    if let Some((wx, wy)) = screen_to_world_point(mx, my, ox, oy, px_v, py_v, z_v) {
                        if let Some(ni) = hit_test_node_rects(&pos_snap, wx, wy) {
                            if let Some(k) = batch_keys.get(ni) {
                                write_selected(Some(k.clone()));
                                cx.notify();
                                return;
                            }
                        }
                    }
                }
                // 2. Edge curve hit-test (Message edges first, then Spawn edges)
                if let Some(edge_sel) = hit_test_edges_screen(&hit_edges_up, &pos_snap, mx, my, ox, oy, px_v, py_v, z_v) {
                    write_selected_edge(Some(edge_sel));
                    cx.notify();
                    return;
                }
                // 3. Background click clears both node & edge selection
                write_selected(None);
                write_selected_edge(None);
                cx.notify();
            }
        }))
        .on_mouse_up_out(MouseButton::Left, cx.listener(|_this, _ev, _w, cx| {
            let changed = VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let (wn, _) = finish_node_drag(&mut st);
                let was = st.dragging || wn;
                st.dragging = false;
                st.hovered_edge = None;
                was
            });
            if changed {
                cx.notify();
            }
        }))
        .child(lines_canvas);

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
                    .on_mouse_up(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                    .on_click(cx.listener(|_this, _ev, _w, cx| {
                        cx.stop_propagation();
                        write_scope(GraphScope::All);
                        write_selected(None);
                        write_selected_edge(None);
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
        // Clickable midpoint pill badges on visible Message edges (Send & Receive).
        if show_message_edges
            && matches!(lod, RenderLod::FullCards | RenderLod::SimpleCards)
            && zoom >= 0.35
            && !visible_msg_edges.is_empty()
        {
            let mut pills_layer = div().absolute().inset_0().w_full().h_full();
            let pill_scale = zoom.clamp(0.68, 1.12);
            let pill_h = 18.0 * pill_scale;
            let pill_fs = 9.5 * pill_scale;
            let pill_icon_sz = 9.5 * pill_scale;
            for (ei, e) in visible_msg_edges.iter().take(120).enumerate() {
                let bz = route_message_bezier(
                    positions[e.from_idx],
                    positions[e.to_idx],
                    NODE_W,
                    NODE_H,
                    e.visual_kind,
                    e.has_reverse,
                    spawn_pair_set.contains(&(e.from_idx, e.to_idx)),
                );
                let (mwx, mwy) = bz.midpoint();
                let sx = pan_x + mwx * zoom;
                let sy = pan_y + mwy * zoom;
                let count_txt = e.total_count.to_string();
                let pill_w = (26.0 + count_txt.len() as f32 * 6.5) * pill_scale;
                let col = edge_color_for_role(p, e.visual_kind);
                let (ic_name, kind_str) = match e.visual_kind {
                    EdgeDirectionRole::Send => ("send", "Send"),
                    EdgeDirectionRole::Receive => ("mail", "Receive"),
                };
                let is_sel = selected_edge.as_ref().map(|s| s.key() == e.key).unwrap_or(false);
                let is_hov = hovered_edge_now.as_ref().map(|s| s.key() == e.key).unwrap_or(false);
                let sel_obj = EdgeSelection::Message {
                    key: e.key.clone(),
                    from_key: e.from_key.clone(),
                    to_key: e.to_key.clone(),
                };
                let tip = format!(
                    "{}: {} → {} ({} msg{}) — Click for details",
                    kind_str,
                    e.from_name,
                    e.to_name,
                    e.total_count,
                    if e.total_count == 1 { "" } else { "s" }
                );
                let pill_id = format!("agent-graph-msg-pill-{}", ei);
                pills_layer = pills_layer.child(
                    div()
                        .id(SharedString::from(pill_id.clone()))
                        .debug_selector(move || pill_id.clone())
                        .absolute()
                        .left(px(sx - pill_w * 0.5))
                        .top(px(sy - pill_h * 0.5))
                        .h(px(pill_h))
                        .min_w(px(pill_w))
                        .px(px(5.0 * pill_scale))
                        .rounded_full()
                        .bg(if is_sel { col.alpha(0.26) } else { p.c(&p.bg_card).alpha(0.94) })
                        .border(px(if is_sel || is_hov { 1.4 } else { 1.0 }))
                        .border_color(if is_sel || is_hov { col } else { col.alpha(0.65) })
                        .hover(move |st| st.bg(col.alpha(0.24)).border_color(col))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap(px(3.0 * pill_scale))
                        .tooltip(tooltip_for(tip))
                        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_up(MouseButton::Left, |_ev, _w, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |_this, _ev, _w, cx| {
                            cx.stop_propagation();
                            write_selected_edge(Some(sel_obj.clone()));
                            cx.notify();
                        }))
                        .child(icon(ic_name, pill_icon_sz, col))
                        .child(
                            div()
                                .font_family(MONO_FONT)
                                .text_size(px(pill_fs))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(col)
                                .child(count_txt),
                        ),
                );
            }
            content = content.child(pills_layer);
        }

        match lod {
            RenderLod::FullCards => {
                let mut nodes_layer = div().absolute().inset_0().w_full().h_full();
                for &i in &visible_indices {
                    let Some(node) = nodes.get(i) else { continue };
                    let (x, y) = positions[i];
                    let is_sel = selected_local == Some(i);
                    let is_drag = dragging_node_key.as_deref() == Some(node.key.as_str());
                    nodes_layer = nodes_layer.child(render_node_card(
                        &node.card,
                        node.slot_idx.unwrap_or(usize::MAX),
                        i,
                        cur_scope_tag,
                        is_drag,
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
                    let is_drag = dragging_node_key.as_deref() == Some(node.key.as_str());
                    nodes_layer = nodes_layer.child(render_simple_node_card(
                        node,
                        i,
                        cur_scope_tag,
                        is_drag,
                        x,
                        y,
                        pan_x,
                        pan_y,
                        zoom,
                        selected_local == Some(i),
                        p,
                        cx,
                    ));
                }
                content = content.child(nodes_layer);
            }
            RenderLod::BatchRects => {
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
                if let Some(si) = selected_local {
                    if visible_flag[si] {
                        let (wx, wy) = positions[si];
                        let node = &nodes[si];
                        let is_drag = dragging_node_key.as_deref() == Some(node.key.as_str());
                        content = content.child(render_node_card(
                            &node.card,
                            node.slot_idx.unwrap_or(usize::MAX),
                            si,
                            cur_scope_tag,
                            is_drag,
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
                let cell_px = 42.0_f32;
                let clusters = compute_clusters(&visible_indices, positions, zoom, NODE_W, NODE_H, cell_px);
                let mut items = Vec::with_capacity(clusters.len().min(1200));
                let mut badges_layer = div().absolute().inset_0().w_full().h_full();
                for cl in clusters.iter().take(1200) {
                    let count = cl.members.len();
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
                            .on_mouse_up(MouseButton::Left, |_ev, _w, cx| {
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
                                if center_x.is_finite() && center_y.is_finite() {
                                    VIEW_STATE.with(|cell| {
                                        let mut st = cell.borrow_mut();
                                        let target_z = 0.65_f32.clamp(MIN_ZOOM, MAX_ZOOM);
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
            }
        }
    }

    // 2. Responsive top toolbar: constrained within pane width so controls never clip at 376px.
    let legend_running_color = p.c(&p.running);
    let legend_idle_color = p.c(&p.idle);
    let legend_saved_color = p.c(&p.text_faint);
    let show_legend_labels = vp_w >= 620.0;
    let show_legend_dots = vp_w >= 360.0;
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
    let hover_bg_tb = p.c(&p.bg_hover);
    let msg_toggle_tip = if show_message_edges {
        format!(
            "Message edges ON ({}) · Violet = Send, Green = Receive · Click to hide",
            total_msg_edge_count
        )
    } else {
        format!("Message edges OFF ({}) · Click to show Send/Receive edges", total_msg_edge_count)
    };
    let mut msg_toggle_btn = div()
        .id("agent-graph-msg-edges-toggle")
        .debug_selector(|| "agent-graph-msg-edges-toggle".to_string())
        .flex_shrink_0()
        .h(px(24.0))
        .px(px(6.0))
        .rounded(px(5.0))
        .bg(if show_message_edges {
            p.c(&p.bg_elevated)
        } else {
            p.c(&p.bg_card)
        })
        .border_1()
        .border_color(if show_message_edges {
            send_col.alpha(0.5)
        } else {
            border_sub
        })
        .hover(move |st| st.bg(hover_bg_tb))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .tooltip(tooltip_for(msg_toggle_tip))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(cx.listener(|_this, _ev, _w, cx| {
            cx.stop_propagation();
            let now_on = VIEW_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.show_message_edges = !st.show_message_edges;
                if !st.show_message_edges {
                    st.hovered_edge = None;
                }
                st.show_message_edges
            });
            if !now_on {
                if matches!(read_selected_edge(), Some(EdgeSelection::Message { .. })) {
                    write_selected_edge(None);
                }
            }
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.5))
                .child(div().w(px(10.0)).h(px(2.0)).rounded_full().bg(if show_message_edges { send_col } else { text_muted.alpha(0.45) }))
                .child(div().w(px(10.0)).h(px(2.0)).rounded_full().bg(if show_message_edges { recv_col } else { text_muted.alpha(0.45) })),
        );
    if vp_w >= 430.0 {
        let lbl = if total_msg_edge_count > 0 {
            format!("Msg {}", total_msg_edge_count)
        } else {
            "Msg".to_string()
        };
        msg_toggle_btn = msg_toggle_btn.child(
            div()
                .font_family(MONO_FONT)
                .text_size(px(9.5))
                .text_color(if show_message_edges { p.c(&p.text_primary) } else { text_muted })
                .whitespace_nowrap()
                .child(lbl),
        );
    }

    let auto_layout_tip = if has_manual_positions {
        "Auto-layout: prevent overlaps & reset dragged node positions"
    } else {
        "Auto-layout: re-arrange nodes without overlaps & fit"
    };
    let auto_layout_btn = div()
        .id("agent-graph-auto-layout")
        .debug_selector(|| "agent-graph-auto-layout".to_string())
        .flex_shrink_0()
        .w(px(26.0))
        .h(px(24.0))
        .rounded(px(5.0))
        .when(has_manual_positions, |d| {
            d.bg(accent.alpha(0.14)).border_1().border_color(accent.alpha(0.45))
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |st| st.bg(hover_bg_tb))
        .tooltip(tooltip_for(auto_layout_tip))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            cx.stop_propagation();
            reset_auto_layout_for_scope(cur_scope_tag);
            cx.notify();
        }))
        .child(icon("layers", 13.0, if has_manual_positions { accent } else { text_muted }));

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
        .on_mouse_up(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_scroll(|_ev, _w, cx: &mut gpui_kit::App| {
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
                .min_w(px(56.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .px(px(2.0))
                .font_family(MONO_FONT)
                .text_size(px(10.5))
                .text_color(text_muted)
                .tooltip(tooltip_for(ws_tip.clone()))
                .child(if scope == GraphScope::Workspace {
                    if vp_w < 460.0 { ws_short } else { format!("Workspace: {}", ws_short) }
                } else {
                    lod_label
                }),
        )
        .child(msg_toggle_btn)
        .child(auto_layout_btn)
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
                .hover(move |st| st.bg(hover_bg_tb))
                .tooltip(tooltip_for("Refresh topology and fit to screen"))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_mouse_up(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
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
        if show_message_edges && show_legend_labels {
            top_toolbar = top_toolbar
                .child(legend_chip("ag-tip-legend-send", "Send", send_col, "Outbound message edge (click for details)"))
                .child(legend_chip("ag-tip-legend-recv", "Recv", recv_col, "Inbound message edge (click for details)"));
        }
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
            .on_mouse_up(MouseButton::Left, |_ev, _w, cx| {
                cx.stop_propagation();
            })
            .on_scroll(|_ev, _w, cx: &mut gpui_kit::App| {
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

    // 4. Detail popover for either the selected node or the selected edge (mutually exclusive).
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
    } else if let Some(ref edge_sel) = selected_edge {
        if let Some(pop) = render_edge_detail_popover(
            edge_sel,
            &nodes,
            &edge_meta.message_edges,
            &edge_meta.spawn_tasks,
            vp_w,
            vp_h,
            p,
            cx,
        ) {
            content = content.child(pop);
        } else {
            write_selected_edge(None);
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

    #[test]
    fn test_node_drag_threshold_zoom_scaling_and_auto_layout_reset() {
        let mut st = CanvasViewState::default();
        st.zoom = 0.5;
        st.positions = vec![(100.0, 200.0), (400.0, 200.0)];
        st.dragging_node = Some(NodeDragState {
            scope_tag: 1,
            node_key: "node-a".into(),
            node_idx: 0,
            start_mx: 50.0,
            start_my: 60.0,
            start_wx: 100.0,
            start_wy: 200.0,
            moved: false,
        });

        // Sub-threshold jitter (< 4px) must NOT count as a drag.
        assert!(!step_node_drag(&mut st, 52.0, 61.0));
        assert!(!st.suppress_next_node_click);
        assert_eq!(st.positions[0], (100.0, 200.0));

        // Moving 50px right and 25px down at zoom 0.5 shifts world position by (+100, +50).
        assert!(step_node_drag(&mut st, 100.0, 85.0));
        assert!(st.suppress_next_node_click);
        assert!((st.positions[0].0 - 200.0).abs() < 1e-3);
        assert!((st.positions[0].1 - 250.0).abs() < 1e-3);
        assert_eq!(
            st.manual_positions.get(&1).and_then(|m| m.get("node-a")).copied(),
            Some((200.0, 250.0))
        );

        let (was_node, moved) = finish_node_drag(&mut st);
        assert!(was_node && moved);
        assert!(st.dragging_node.is_none());
        assert!(st.suppress_next_node_click);
    }

    #[test]
    fn test_edge_hit_testing_prefers_message_edge_and_supports_spawn_edge() {
        let positions = vec![(0.0_f32, 100.0_f32), (300.0_f32, 100.0_f32)];
        let send_sel = EdgeSelection::Message {
            key: "msg:a->b".into(),
            from_key: "a".into(),
            to_key: "b".into(),
        };
        let recv_sel = EdgeSelection::Message {
            key: "msg:b->a".into(),
            from_key: "b".into(),
            to_key: "a".into(),
        };
        let spawn_sel = EdgeSelection::Spawn {
            key: "spawn:a->b".into(),
            parent_key: "a".into(),
            child_key: "b".into(),
        };
        let hit_edges = vec![
            HitEdgeEntry {
                selection: send_sel.clone(),
                src_idx: 0,
                dst_idx: 1,
                kind: HitEdgeKind::Message {
                    visual_kind: EdgeDirectionRole::Send,
                    has_reverse: true,
                    has_spawn_between: true,
                },
            },
            HitEdgeEntry {
                selection: recv_sel.clone(),
                src_idx: 1,
                dst_idx: 0,
                kind: HitEdgeKind::Message {
                    visual_kind: EdgeDirectionRole::Receive,
                    has_reverse: true,
                    has_spawn_between: true,
                },
            },
            HitEdgeEntry {
                selection: spawn_sel.clone(),
                src_idx: 0,
                dst_idx: 1,
                kind: HitEdgeKind::Spawn,
            },
        ];

        let send_mid = route_message_bezier(positions[0], positions[1], NODE_W, NODE_H, EdgeDirectionRole::Send, true, true).midpoint();
        let recv_mid = route_message_bezier(positions[1], positions[0], NODE_W, NODE_H, EdgeDirectionRole::Receive, true, true).midpoint();
        let spawn_mid = route_spawn_bezier(positions[0], positions[1], NODE_W, NODE_H).midpoint();

        assert_eq!(
            hit_test_edges_screen(&hit_edges, &positions, send_mid.0, send_mid.1, 0.0, 0.0, 0.0, 0.0, 1.0),
            Some(send_sel)
        );
        assert_eq!(
            hit_test_edges_screen(&hit_edges, &positions, recv_mid.0, recv_mid.1, 0.0, 0.0, 0.0, 0.0, 1.0),
            Some(recv_sel)
        );
        assert_eq!(
            hit_test_edges_screen(&hit_edges, &positions, spawn_mid.0, spawn_mid.1, 0.0, 0.0, 0.0, 0.0, 1.0),
            Some(spawn_sel)
        );
        assert_eq!(
            hit_test_edges_screen(&hit_edges, &positions, 500.0, 500.0, 0.0, 0.0, 0.0, 0.0, 1.0),
            None
        );
    }

    #[test]
    fn test_send_and_receive_edge_colors_are_distinct_across_shipped_themes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/themes");
        let mut checked = 0usize;
        for entry in std::fs::read_dir(&dir).expect("themes dir must exist") {
            let p = entry.expect("dir entry").path();
            if p.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let raw = std::fs::read_to_string(&p).expect("read theme json");
            let pal: ThemePalette = serde_json::from_str(&raw).expect("parse theme json");
            let s = edge_send_color(&pal);
            let r = edge_receive_color(&pal);
            let dh = (s.h - r.h).abs();
            let hue_sep = dh.min(1.0 - dh);
            assert!(
                hue_sep >= 0.15,
                "theme {:?} Send ({:?}) and Receive ({:?}) edge hues must be well separated (sep={})",
                p.file_name(), s, r, hue_sep
            );
            checked += 1;
        }
        assert!(checked >= 5, "expected at least 5 shipped themes, checked {}", checked);
    }

    #[cfg(feature = "test-support")]
    #[gpui_kit::test]
    fn test_gpui_graph_drag_node_message_edges_and_edge_detail_popover_e2e(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{Modifiers, MouseButton};

        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });

        // Reset graph thread-locals for deterministic test isolation.
        write_scope(GraphScope::Session);
        write_selected(None);
        write_selected_edge(None);
        reset_auto_layout_for_scope(scope_tag(GraphScope::Session));

        let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

        // Build a 2-node parent/child session graph with bidirectional Send & Receive agent messages.
        app_entity.update(cx, |a, cx| {
            let mut root = mk_session("leader-agent", "C:\\ws-graph-e2e", None, AgentRole::Root);
            root.status = AgentStatus::Running;
            root.blocks.push(crate::mock::Block::Spawn {
                child_name: "worker-agent".into(),
                child_agent_idx: 1,
                task: "Audit graph layout and edges".into(),
                model: "test/model".into(),
            });
            root.blocks.push(crate::mock::Block::AgentMessage {
                direction: "out".into(),
                peer_name: "worker-agent".into(),
                peer_role: "child".into(),
                peer_agent_idx: 1,
                label: "Sent agent message".into(),
                body: "Please inspect message edge routing".into(),
                delivery: "delivered".into(),
                time: "20:10".into(),
            });
            root.blocks.push(crate::mock::Block::AgentMessage {
                direction: "in".into(),
                peer_name: "worker-agent".into(),
                peer_role: "child".into(),
                peer_agent_idx: 1,
                label: "Agent message".into(),
                body: "All checks passed with zero overlaps!".into(),
                delivery: "delivered".into(),
                time: "20:12".into(),
            });

            let mut child = mk_session("worker-agent", "C:\\ws-graph-e2e", Some(0), AgentRole::Child);
            child.status = AgentStatus::Idle;
            child.blocks.push(crate::mock::Block::AgentMessage {
                direction: "in".into(),
                peer_name: "leader-agent".into(),
                peer_role: "parent".into(),
                peer_agent_idx: 0,
                label: "Agent message".into(),
                body: "Please inspect message edge routing".into(),
                delivery: "delivered".into(),
                time: "20:10".into(),
            });
            child.blocks.push(crate::mock::Block::AgentMessage {
                direction: "out".into(),
                peer_name: "leader-agent".into(),
                peer_role: "parent".into(),
                peer_agent_idx: 0,
                label: "Sent agent message".into(),
                body: "All checks passed with zero overlaps!".into(),
                delivery: "delivered".into(),
                time: "20:12".into(),
            });

            a.sessions = vec![root, child];
            a.focus_agent_idx = 0;
            a.sidebar_open = false;
            // Mount the Graph pane directly in the active preset tree.
            a.preset_idx = 0;
            a.bundle.trees[0] = TileNode::Leaf {
                id: "graph-e2e-leaf".into(),
                pane_type: PaneType::Graph,
                agent_idx: 0,
            };
            cx.notify();
        });

        let pump = |cx: &mut gpui_kit::VisualTestContext| {
            for _ in 0..3 {
                cx.update(|w, cx| crate::test_redraw(w, cx));
                cx.run_until_parked();
            }
        };
        pump(cx);

        // 1. Both node cards AND both Send/Receive message edge pills must render without overlapping.
        let b0 = cx.debug_bounds("agent-graph-node-0").expect("node 0 rendered");
        let b1 = cx.debug_bounds("agent-graph-node-1").expect("node 1 rendered");
        let pill0 = cx.debug_bounds("agent-graph-msg-pill-0").expect("send edge pill rendered");
        let pill1 = cx.debug_bounds("agent-graph-msg-pill-1").expect("receive edge pill rendered");

        // Verify node 0 and node 1 do not overlap and pills are vertically separated (Send above, Receive below).
        let overlap_nodes = b0.origin.x < b1.origin.x + b1.size.width
            && b1.origin.x < b0.origin.x + b0.size.width
            && b0.origin.y < b1.origin.y + b1.size.height
            && b1.origin.y < b0.origin.y + b0.size.height;
        assert!(!overlap_nodes, "nodes must not overlap: {:?} vs {:?}", b0, b1);
        let pill_sep_y = (f32::from(pill0.center().y) - f32::from(pill1.center().y)).abs();
        assert!(pill_sep_y > 25.0, "Send and Receive midpoint pills must be clearly separated: sep_y={}", pill_sep_y);

        // 2. Drag node 1 vertically downward by +90px and verify it actually moves without opening node popover!
        let start_pt = b1.center();
        let end_pt = point(start_pt.x + px(40.0), start_pt.y + px(90.0));
        cx.simulate_mouse_down(start_pt, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(point(start_pt.x + px(15.0), start_pt.y + px(30.0)), Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_move(end_pt, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end_pt, MouseButton::Left, Modifiers::default());
        pump(cx);

        let b1_after = cx.debug_bounds("agent-graph-node-1").expect("node 1 still rendered after drag");
        let moved_dy = f32::from(b1_after.origin.y) - f32::from(b1.origin.y);
        let moved_dx = f32::from(b1_after.origin.x) - f32::from(b1.origin.x);
        assert!(
            moved_dy > 60.0 && moved_dx > 20.0,
            "node 1 must move when dragged: dx={}, dy={} (before={:?}, after={:?})",
            moved_dx, moved_dy, b1, b1_after
        );
        assert!(
            cx.debug_bounds("agent-graph-detail-popover").is_none(),
            "dragging a node must NOT trigger a phantom click opening detail popover"
        );

        // 3. Click message edge pill -> must open Edge Detail popover!
        let pill0_now = cx.debug_bounds("agent-graph-msg-pill-0").expect("pill 0 after drag");
        cx.simulate_click(pill0_now.center(), Modifiers::default());
        pump(cx);
        assert!(
            cx.debug_bounds("agent-graph-edge-popover").is_some(),
            "clicking a message edge pill must open agent-graph-edge-popover"
        );
        assert!(matches!(read_selected_edge(), Some(EdgeSelection::Message { .. })));

        // 3b. Click reverse-edge switcher inside the popover -> switches to the opposite direction edge!
        let first_edge_key = read_selected_edge().map(|e| e.key().to_string()).unwrap_or_default();
        let rev_btn = cx.debug_bounds("ag-edge-switch-reverse").expect("reverse-edge switch chip rendered");
        cx.simulate_click(rev_btn.center(), Modifiers::default());
        pump(cx);
        let second_edge_key = read_selected_edge().map(|e| e.key().to_string()).unwrap_or_default();
        assert_ne!(first_edge_key, second_edge_key, "reverse switcher must flip to the opposite message edge");
        assert!(cx.debug_bounds("agent-graph-edge-popover").is_some());

        // 4. Click normal single click on node 0 -> switches from edge popover to node detail popover!
        let b0_now = cx.debug_bounds("agent-graph-node-0").expect("node 0 bounds");
        cx.simulate_click(b0_now.center(), Modifiers::default());
        pump(cx);
        assert!(
            cx.debug_bounds("agent-graph-detail-popover").is_some(),
            "clicking node 0 after a drag must work normally and open detail popover"
        );
        assert!(cx.debug_bounds("agent-graph-edge-popover").is_none());

        // 5. Click Auto Layout button -> resets manual position back to aligned layout!
        let auto_btn = cx.debug_bounds("agent-graph-auto-layout").expect("auto layout button");
        cx.simulate_click(auto_btn.center(), Modifiers::default());
        pump(cx);
        let b1_reset = cx.debug_bounds("agent-graph-node-1").expect("node 1 after auto-layout");
        assert!(
            (f32::from(b1_reset.origin.y) - f32::from(b1.origin.y)).abs() < 15.0,
            "Auto Layout must reset dragged node position cleanly: orig={:?}, reset={:?}",
            b1, b1_reset
        );

        // 6. Toggle message edges off -> pills hide; toggle back on -> pills return!
        let msg_btn = cx.debug_bounds("agent-graph-msg-edges-toggle").expect("msg toggle button");
        cx.simulate_click(msg_btn.center(), Modifiers::default());
        pump(cx);
        assert!(cx.debug_bounds("agent-graph-msg-pill-0").is_none(), "message edge pills must hide when toggled off");
        // 6b. While message edges are hidden, clicking directly on the Spawn edge curve opens Spawn edge details!
        let b0_sp = cx.debug_bounds("agent-graph-node-0").expect("node 0 for spawn hit");
        let b1_sp = cx.debug_bounds("agent-graph-node-1").expect("node 1 for spawn hit");
        let spawn_mid_pt = point(
            px((f32::from(b0_sp.origin.x + b0_sp.size.width) + f32::from(b1_sp.origin.x)) * 0.5),
            px((f32::from(b0_sp.center().y) + f32::from(b1_sp.center().y)) * 0.5),
        );
        cx.simulate_click(spawn_mid_pt, Modifiers::default());
        pump(cx);
        assert!(
            matches!(read_selected_edge(), Some(EdgeSelection::Spawn { .. })),
            "clicking directly on the Spawn Bezier curve must select EdgeSelection::Spawn, got {:?}",
            read_selected_edge()
        );
        assert!(cx.debug_bounds("agent-graph-edge-popover").is_some(), "Spawn edge popover must open");

        // 6c. Toggle message edges back on -> pills reappear!
        let msg_btn2 = cx.debug_bounds("agent-graph-msg-edges-toggle").expect("msg toggle button 2");
        cx.simulate_click(msg_btn2.center(), Modifiers::default());
        pump(cx);
        assert!(cx.debug_bounds("agent-graph-msg-pill-0").is_some(), "message edge pills must reappear when toggled back on");
    }
}