//! GPUI rendering and event wiring for the self-contained PaneDock component.
//! Uses `Window::on_mouse_event` inside a `canvas` paint callback (verified GPUI 0.3.0 API),
//! avoiding `on_drag` thresholds, `active_drag` ownership and `thread_local` state.

use super::bridge::from_tile_node;
use super::geometry::{compute_layout, Point2, Rect};
use super::tree::{Direction, Node};
use super::DragState;
use crate::state::{PrimeAgentApp, TileNode};
use crate::theme::ThemePalette;

/// Find a leaf by id in a tile tree (used to resolve `zoomed_leaf`).
pub fn find_leaf_node<'a>(node: &'a TileNode, target_id: &str) -> Option<&'a TileNode> {
    match node {
        TileNode::Leaf { id, .. } if id == target_id => Some(node),
        TileNode::Leaf { .. } => None,
        TileNode::Split { first, second, .. } => {
            find_leaf_node(first, target_id).or_else(|| find_leaf_node(second, target_id))
        }
    }
}

/// Resolve the tree to render for the workspace. When `zoomed_leaf` is set and exists in `tree`,
/// returns an owned tree containing only that leaf so the normal workspace container renders it
/// filling the full workspace. Falls back to `None` (render full tree) if the zoom target is gone.
pub fn effective_workspace_tree(app: &PrimeAgentApp, tree: &TileNode) -> Option<TileNode> {
    app.zoomed_leaf
        .as_deref()
        .and_then(|zid| find_leaf_node(tree, zid).cloned())
}
use gpui_kit::{
    bounds, canvas, div, fill, outline, point, prelude::*, px, size, AnyElement, App, BorderStyle,
    Context, CursorStyle, DispatchPhase, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, SharedString, Window,
};

pub fn point_to_rect(b: gpui_kit::Bounds<Pixels>) -> Rect {
    Rect::new(f32::from(b.origin.x), f32::from(b.origin.y), f32::from(b.size.width), f32::from(b.size.height))
}

fn to_gpui_bounds(r: Rect) -> gpui_kit::Bounds<Pixels> {
    bounds(point(px(r.x), px(r.y)), size(px(r.w.max(0.0)), px(r.h.max(0.0))))
}

/// Render the full binary tree (Split nodes rendered by component; Leaf content supplied by host closure).
/// Flex ratios and `compute_layout` use the exact same `ratio.clamp(0.0, 1.0)` and gap width, so the two
/// never diverge.
pub fn render_tree_with_leaf<F>(
    node: &TileNode,
    gap_px: f32,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
    render_leaf: &F,
) -> AnyElement
where
    F: Fn(&TileNode, &mut Context<PrimeAgentApp>) -> AnyElement,
{
    match node {
        TileNode::Leaf { .. } => render_leaf(node, cx),
        TileNode::Split { horizontal, ratio, first, second } => {
            let r = ratio.clamp(0.0, 1.0);
            let aw = (r * 1000.0).max(0.001);
            let bw = ((1.0 - r) * 1000.0).max(0.001);
            let a_div = div()
                .flex_basis(px(0.)).flex_grow(aw).flex_shrink(1.0).min_w_0().min_h_0().overflow_hidden()
                .when(*horizontal, |d| d.h_full())
                .when(!*horizontal, |d| d.w_full())
                .child(render_tree_with_leaf(first, gap_px, p, cx, render_leaf));
            let b_div = div()
                .flex_basis(px(0.)).flex_grow(bw).flex_shrink(1.0).min_w_0().min_h_0().overflow_hidden()
                .when(*horizontal, |d| d.h_full())
                .when(!*horizontal, |d| d.w_full())
                .child(render_tree_with_leaf(second, gap_px, p, cx, render_leaf));

            let bar_key = {
                let nt = from_tile_node(node);
                let Node::Split { before, after, .. } = nt else { unreachable!() };
                format!("dock-{}", super::tree::split_id_of(&before, &after).as_element_key())
            };
            let bar_key_for_sel = bar_key.clone();
            let line_color = p.c(&p.border_strong);

            let splitter = div()
                .id(SharedString::from(bar_key))
                .debug_selector(move || bar_key_for_sel)
                .flex_shrink_0()
                .bg(p.c(&p.bg_window))
                .hover(move |s| s.bg(line_color))
                .cursor(if *horizontal { CursorStyle::ResizeLeftRight } else { CursorStyle::ResizeUpDown })
                .when(*horizontal, |d| d.w(px(gap_px)).h_full().flex().items_center().justify_center())
                .when(!*horizontal, |d| d.h(px(gap_px)).w_full().flex().items_center().justify_center())
                .child(
                    div()
                        .when(*horizontal, |d| d.w(px(2.)).h(px(36.)))
                        .when(!*horizontal, |d| d.h(px(2.)).w(px(36.)))
                        .rounded_full()
                        .bg(line_color),
                );

            div()
                .when(*horizontal, |d| d.flex().flex_row().h_full().w_full())
                .when(!*horizontal, |d| d.flex().flex_col().w_full().h_full())
                .min_w_0().min_h_0().overflow_hidden()
                .child(a_div)
                .child(splitter)
                .child(b_div)
                .into_any_element()
        }
    }
}

/// Header blank-area drag handle (`pane_frame.rs`). Does NOT use `on_drag`.
pub fn pane_header_drag_spacer(
    leaf_id: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let key = format!("pane-head-drag-{}", leaf_id);
    let leaf_c = leaf_id.to_string();
    let weak_app = cx.weak_entity();
    div()
        .id(SharedString::from(key.clone()))
        .debug_selector(move || key.clone())
        .flex_1()
        .h_full()
        .min_w(px(12.))
        .cursor(CursorStyle::OpenHand)
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, _w: &mut Window, cx: &mut App| {
            let mp = Point2::new(f32::from(ev.position.x), f32::from(ev.position.y));
            let leaf = leaf_c.clone();
            let _ = weak_app.update(cx, |this, cx| {
                this.begin_pane_dock_header_drag(&leaf, mp, cx);
            });
        })
}

/// Workspace shell rendered by `app.rs` instead of raw `render_node(self, &tree, cx)` + preview overlay.
/// The canvas is an absolute child of the same `relative` box as `render_tree_with_leaf`, so its bounds
/// equal the exact workspace pixel box on screen (no `p_2` offset drift, no 1x1 measurement bug).
/// Preview quads are painted inside this canvas AFTER `body` paints, so they appear above all panes
/// and their coordinates are window-absolute (matching `MouseEvent.position` 1:1).
pub fn render_workspace_container(
    app: &PrimeAgentApp,
    tree: &TileNode,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let weak_for_prepaint = cx.weak_entity();
    let weak_for_paint = cx.weak_entity();
    let gap_px = app.pane_dock.gap_px;

    let zoomed_tree = effective_workspace_tree(app, tree);
    let tree_to_render = zoomed_tree.as_ref().unwrap_or(tree);

    let body = render_tree_with_leaf(
        tree_to_render,
        gap_px,
        p,
        cx,
        &|leaf_node: &TileNode, lcx: &mut Context<PrimeAgentApp>| {
            if let TileNode::Leaf { id, pane_type, agent_idx } = leaf_node {
                crate::layout::render_leaf(app, id, pane_type, *agent_idx, lcx).into_any_element()
            } else {
                unreachable!()
            }
        },
    );

    let accent = p.c(&p.accent);
    let border_strong = p.c(&p.border_strong);
    let canvas_el = canvas(
        move |b: gpui_kit::Bounds<Pixels>, _w: &mut Window, cx: &mut App| {
            let r = point_to_rect(b);
            let _ = weak_for_prepaint.update(cx, |this, _| {
                this.pane_dock.root_bounds = r;
            });
        },
        move |b: gpui_kit::Bounds<Pixels>, (), window: &mut Window, cx: &mut App| {
            let root_r = point_to_rect(b);

            // 1. Register window-level mouse listeners (no hitbox filter: outside-window release still delivered).
            let w_down = weak_for_paint.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase: DispatchPhase, window: &mut Window, cx: &mut App| {
                if phase != DispatchPhase::Capture { return; }
                let mut handled = false;
                let _ = w_down.update(cx, |app, cx| {
                    let mut pd = std::mem::take(&mut app.pane_dock);
                    handled = pd.gpui_mouse_down(app, ev, window, cx);
                    app.pane_dock = pd;
                });
                if handled {
                    window.refresh();
                }
            });

            let w_move = weak_for_paint.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase: DispatchPhase, _window: &mut Window, cx: &mut App| {
                if phase != DispatchPhase::Capture { return; }
                let _ = w_move.update(cx, |app, cx| {
                    let mut pd = std::mem::take(&mut app.pane_dock);
                    pd.gpui_mouse_move(app, ev, cx);
                    app.pane_dock = pd;
                });
            });

            let w_up = weak_for_paint.clone();
            window.on_mouse_event(move |ev: &MouseUpEvent, phase: DispatchPhase, window: &mut Window, cx: &mut App| {
                if phase != DispatchPhase::Capture { return; }
                let mut committed = false;
                let _ = w_up.update(cx, |app, cx| {
                    let mut pd = std::mem::take(&mut app.pane_dock);
                    committed = pd.gpui_mouse_up(app, ev, cx);
                    app.pane_dock = pd;
                });
                if committed {
                    window.refresh();
                }
            });

            // 2. Cursor style during splitter drag: recorded via `set_window_cursor_style` in Paint phase
            // so `window.reset_cursor_style` after each event keeps resize cursor (window.rs:6549-6558, 4948).
            let state_info = weak_for_paint.update(cx, |app, _| {
                let dragging_split = match &app.pane_dock.drag_state {
                    DragState::Splitter { direction, moved: true, .. } => Some(*direction),
                    _ => None,
                };
                (dragging_split, app.pane_dock.drag_state.clone())
            });
            if let Ok((dragging_dir, st)) = state_info {
                if let Some(dir) = dragging_dir {
                    window.set_window_cursor_style(match dir {
                        Direction::Horizontal => CursorStyle::ResizeLeftRight,
                        Direction::Vertical => CursorStyle::ResizeUpDown,
                    });
                }
                match st {
                    DragState::PaneDragging { mouse, target, .. } => {
                        if let Some(dt) = target {
                            let b_prev = to_gpui_bounds(dt.preview_bounds);
                            window.paint_quad(fill(b_prev, accent.alpha(0.20)));
                            window.paint_quad(outline(b_prev, accent, BorderStyle::Solid));
                        }
                        let ghost = Rect::new(mouse.x + 12.0, mouse.y + 12.0, 96.0, 18.0);
                        window.paint_quad(fill(to_gpui_bounds(ghost), accent.alpha(0.85)));
                    }
                    DragState::PaneArmed { .. } => {}
                    _ => {}
                }
            }
            let _ = (root_r, border_strong);
        },
    )
    .size_full();

    div()
        .relative()
        .size_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .child(body)
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .size_full()
                .min_w_0()
                .min_h_0()
                .child(canvas_el),
        )
        .into_any_element()
}
