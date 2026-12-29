//! Smooth free-tiling drag and splitter resize using GPUI native on_drag + capture mouse events.
//! No deadbands, stable element IDs, preview-only docking until mouseup, clean state reset on release.

use std::cell::RefCell;
use std::collections::HashMap;
use gpui_kit::{prelude::*, div, px, MouseButton, SharedString, Context, Render};
use crate::state::PrimeAgentApp;
use crate::tile_ops::{self, DockEdge};

#[derive(Clone, Debug)]
pub enum TileDragKind {
    Splitter { path: Vec<usize>, horizontal: bool, start_ratio: f32, span_px: f32 },
    Pane { leaf_id: String, title: String },
}

#[derive(Default)]
struct DragState {
    // Splitter drag initiated on MouseDown and driven by on_drag_move
    active_split: Option<(Vec<usize>, bool, f32, f32, f32)>, // (path, horizontal, start_ratio, start_mouse_pos, span_px)
    live_ratio: f32,
    split_drag_started: bool,
    // Pane docking drag
    pane_drag: Option<PaneDockDrag>,
}

struct PaneDockDrag {
    src_id: String,
    moved: bool,
    target: Option<(String, DockEdge)>,
    preview_rect: Option<tile_ops::LeafRect>,
}

thread_local! {
    static STATE: RefCell<DragState> = RefCell::new(DragState::default());
    static SPLIT_SPANS: RefCell<HashMap<Vec<usize>, f32>> = RefCell::new(HashMap::new());
    pub static WORKSPACE_ORIGIN: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((0.0, 0.0)) };
    pub static WORKSPACE_SPAN: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((1200.0, 800.0)) };
    pub static PENDING_FOCUS_AGENT: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn register_split_span(path: &[usize], span_px: f32) {
    if !span_px.is_finite() {
        return;
    }
    SPLIT_SPANS.with(|m| { m.borrow_mut().insert(path.to_vec(), span_px.max(40.0)); });
}

pub fn begin_splitter_mouse_down(path: Vec<usize>, horizontal: bool, start_pos: (f32, f32), current_ratio: f32) {
    let span = SPLIT_SPANS
        .with(|m| m.borrow().get(&path).copied().unwrap_or(800.0));
    let span = if span.is_finite() { span.max(80.0) } else { 800.0 };
    let ratio = if current_ratio.is_finite() { current_ratio.clamp(0.12, 0.88) } else { 0.5 };
    let start_axis = if horizontal { start_pos.0 } else { start_pos.1 };
    let start_axis = if start_axis.is_finite() { start_axis } else { 0.0 };
    STATE.with(|d| {
        let mut b = d.borrow_mut();
        b.live_ratio = ratio;
        b.active_split = Some((path, horizontal, ratio, start_axis, span));
        b.split_drag_started = true;
    });
}

/// Update splitter ratio from mouse position with ZERO deadband (exact linear ratio).
pub fn update_splitter_from_mouse(mouse: (f32, f32)) -> Option<f32> {
    STATE.with(|d| {
        let mut b = d.borrow_mut();
        let (path, horiz, start_ratio, start_m, span) = b.active_split.clone()?;
        let cur = if horiz { mouse.0 } else { mouse.1 };
        if !cur.is_finite() || !span.is_finite() || span <= 0.0 {
            return Some(b.live_ratio);
        }
        let raw = start_ratio + (cur - start_m) / span;
        let nr = if raw.is_finite() { raw.clamp(0.12, 0.88) } else { b.live_ratio };
        b.live_ratio = nr;
        let _ = path;
        Some(nr)
    })
}

pub fn commit_live_split_ratio(app: &mut PrimeAgentApp) {
    STATE.with(|d| {
        let b = d.borrow();
        if let Some((ref path, _, _, _, _)) = b.active_split {
            let _ = tile_ops::set_ratio_at_path(&mut app.bundle.trees[app.preset_idx], path, b.live_ratio);
        }
    });
}

pub fn end_splitter_drag() -> bool {
    STATE.with(|d| {
        let mut b = d.borrow_mut();
        let had = b.active_split.take().is_some();
        b.split_drag_started = false;
        had
    })
}

/// Pane dock preview update (only updates preview rectangle, never mutates layout tree during drag)
pub fn update_pane_preview(app: &PrimeAgentApp, mouse: (f32, f32)) -> bool {
    return STATE.with(|d| {
        let mut b = d.borrow_mut();
        let Some(ref mut pd) = b.pane_drag else { return false; };
        pd.moved = true;
        let origin = WORKSPACE_ORIGIN.with(|o| o.get());
        let span = WORKSPACE_SPAN.with(|s| s.get());
        let tree = &app.bundle.trees[app.preset_idx];
        let rects = tile_ops::collect_leaf_rects(tree, origin.0, origin.1, span.0, span.1);
        if let Some((tid, edge)) = tile_ops::hit_test_drop_target(&rects, mouse.0, mouse.1) {
            if tid == pd.src_id {
                pd.target = None;
                pd.preview_rect = None;
            } else {
                pd.preview_rect = compute_preview_rect(&rects, &tid, edge);
                pd.target = Some((tid, edge));
            }
        } else {
            pd.target = None;
            pd.preview_rect = None;
        }
        true
    })
}

fn compute_preview_rect(rects: &[tile_ops::LeafRect], tid: &str, edge: DockEdge) -> Option<tile_ops::LeafRect> {
    let tr = rects.iter().find(|r| r.id == tid)?;
    Some(match edge {
        DockEdge::Left => tile_ops::LeafRect { id: tid.into(), x: tr.x, y: tr.y, w: tr.w * 0.5, h: tr.h },
        DockEdge::Right => tile_ops::LeafRect { id: tid.into(), x: tr.x + tr.w * 0.5, y: tr.y, w: tr.w * 0.5, h: tr.h },
        DockEdge::Top => tile_ops::LeafRect { id: tid.into(), x: tr.x, y: tr.y, w: tr.w, h: tr.h * 0.5 },
        DockEdge::Bottom => tile_ops::LeafRect { id: tid.into(), x: tr.x, y: tr.y + tr.h * 0.5, w: tr.w, h: tr.h * 0.5 },
        DockEdge::Center => tr.clone(),
    })
}

pub fn render_drop_preview_overlay(p: &crate::theme::ThemePalette) -> Option<gpui_kit::AnyElement> {
    let rect = STATE.with(|d| d.borrow().pane_drag.as_ref().and_then(|pd| pd.preview_rect.clone()))?;
    let origin = WORKSPACE_ORIGIN.with(|o| o.get());
    let lx = (rect.x - origin.0).max(0.0);
    let ly = (rect.y - origin.1).max(0.0);
    let accent = p.c(&p.accent);
    Some(
        div()
            .absolute()
            .left(px(lx)).top(px(ly)).w(px(rect.w.max(4.0))).h(px(rect.h.max(4.0)))
            .rounded(px(6.))
            .border_2().border_color(accent)
            .bg(accent.alpha(0.24))
            .into_any_element()
    )
}

/// Clear any pane drag state on mouseup and return commit info if moved and over a valid target.
pub fn finish_pane_drag_on_release() -> Option<(String, String, DockEdge)> {
    STATE.with(|d| {
        let mut b = d.borrow_mut();
        let pd = b.pane_drag.take()?;
        if !pd.moved { return None; }
        let (tid, edge) = pd.target?;
        if tid == pd.src_id { return None; }
        Some((pd.src_id, tid, edge))
    })
}

pub fn start_pane_drag_source(leaf_id: &str) {
    STATE.with(|d| {
        d.borrow_mut().pane_drag = Some(PaneDockDrag {
            src_id: leaf_id.to_string(), moved: false, target: None, preview_rect: None,
        });
    });
}

pub fn clear_all_drags() {
    STATE.with(|d| {
        let mut b = d.borrow_mut();
        b.pane_drag = None;
        b.active_split = None;
        b.split_drag_started = false;
    });
}

pub fn commit_pane_drop(app: &mut PrimeAgentApp, src_id: &str, target_id: &str, edge: DockEdge, cx: &mut Context<PrimeAgentApp>) {
    // Clear zoomed leaf so the reordered tree is actually visible!
    app.zoomed_leaf = None;
    let snap = crate::agent_gui::LayoutSnapshot::capture(app);
    let mut tree = app.bundle.trees[app.preset_idx].clone();
    let ok = if edge == DockEdge::Center {
        tile_ops::swap_leaf_positions(&mut tree, src_id, target_id)
    } else {
        tile_ops::dock_leaf_at(&mut tree, src_id, target_id, edge)
    };
    if ok {
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        app.layout_history.push(crate::agent_gui::LayoutHistoryEntry {
            undo_token: format!("human-dock-{}", now_ms),
            actor: "human".to_string(),
            kind: "dock_pane".to_string(),
            timestamp_ms: now_ms,
            before: snap,
        });
        app.bundle.trees[app.preset_idx] = tree;
        cx.notify();
        cx.refresh_windows();
    }
}

/// Smooth splitter bar: stable element ID, records start on MouseDown, uses native on_drag to keep active_drag alive
pub fn interactive_splitter(
    path: Vec<usize>,
    horizontal: bool,
    current_ratio: f32,
    p: &crate::theme::ThemePalette,
    _cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let id_str = format!("split-bar-{}", path.iter().map(|x| x.to_string()).collect::<Vec<_>>().join("_"));
    let accent = p.c(&p.accent);
    let line_col = p.c(&p.border_strong);
    let bar_bg = p.c(&p.bg_window);
    let path_for_down = path.clone();

    let mut bar = div()
        .id(SharedString::from(id_str))
        .flex_shrink_0()
        .bg(bar_bg)
        .hover(move |s| s.bg(accent))
        .cursor(if horizontal { gpui_kit::CursorStyle::ResizeLeftRight } else { gpui_kit::CursorStyle::ResizeUpDown })
        .on_mouse_down(MouseButton::Left, move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
            let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
            begin_splitter_mouse_down(path_for_down.clone(), horizontal, pos, current_ratio);
            // Record undo snapshot once at drag start
            crate::MAIN_APP.with(|m| {
                if let Some(ref w) = *m.borrow() {
                    let _ = w.update(cx, |this: &mut PrimeAgentApp, _c| {
                        let snap = crate::agent_gui::LayoutSnapshot::capture(this);
                        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                        this.layout_history.push(crate::agent_gui::LayoutHistoryEntry {
                            undo_token: format!("human-resize-{}", now_ms),
                            actor: "human".to_string(), kind: "resize_split".to_string(), timestamp_ms: now_ms, before: snap,
                        });
                    });
                }
            });
            cx.stop_propagation();
        })
        .on_drag(
            TileDragKind::Splitter { path: path.clone(), horizontal, start_ratio: current_ratio, span_px: 800.0 },
            |_d, _offset, _window, cx| cx.new(|_| DragBadgeView { text: String::new() }),
        );
    if horizontal {
        bar = bar.w(px(8.)).h_full().flex().items_center().justify_center()
            .child(div().w(px(2.)).h(px(36.)).rounded_full().bg(line_col));
    } else {
        bar = bar.h(px(8.)).w_full().flex().items_center().justify_center()
            .child(div().h(px(2.)).w(px(36.)).rounded_full().bg(line_col));
    }
    bar
}

pub struct DragBadgeView { pub text: String }
impl Render for DragBadgeView {
    fn render(&mut self, _window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let th = crate::ThemeRegistry::preset_list(cx);
        let p = &th[0];
        div()
            .h(px(20.)).px_2p5().rounded_full()
            .bg(p.c(&p.accent))
            .flex().items_center().justify_center()
            .when(!self.text.is_empty(), |d| d.child(div().text_size(px(10.5)).text_color(p.c(&p.bg_base)).child(self.text.clone())))
            .into_any_element()
    }
}

/// Pane drag handle for headers (starts pane docking drag with preview tracking on root on_drag_move)
pub fn pane_drag_handle<T: Into<SharedString>>(
    leaf_id: &str,
    label: T,
    p: &crate::theme::ThemePalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let leaf_c = leaf_id.to_string();
    let label_s: SharedString = label.into();
    let handle_hover = p.c(&p.bg_hover);
    let text_c = p.c(&p.text_muted);
    div()
        .id(SharedString::from(format!("pane-drag-grip-{}", leaf_id)))
        .w(px(14.)).h_full()
        .cursor(gpui_kit::CursorStyle::OpenHand)
        .flex().items_center().justify_center()
        .hover(move |s| s.bg(handle_hover))
        .on_drag(
            TileDragKind::Pane { leaf_id: leaf_c.clone(), title: label_s.to_string() },
            |d, _offset, _window, cx| {
                let txt = match d { TileDragKind::Pane { title, .. } => title.clone(), _ => String::new() };
                cx.new(|_| DragBadgeView { text: txt })
            },
        )
        .on_mouse_down(MouseButton::Left, move |ev: &gpui_kit::MouseDownEvent, _w, _cx| {
            // Track source for preview math on mouse move (commit ONLY on release if moved)
            STATE.with(|d| {
                d.borrow_mut().pane_drag = Some(PaneDockDrag {
                    src_id: leaf_c.clone(), moved: false, target: None, preview_rect: None,
                });
            });
            let _ = ev;
        })
        .child(icon::icon_grip(text_c))
}

mod icon {
    pub fn icon_grip(c: gpui_kit::Hsla) -> impl gpui_kit::IntoElement {
        crate::icons::icon("dot-menu", 10., c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splitter_ratio_linear_no_deadband() {
        begin_splitter_mouse_down(vec![0], true, (100.0, 50.0), 0.5);
        SPLIT_SPANS.with(|m| { m.borrow_mut().insert(vec![0], 1000.0); });
        // Re-init with registered span
        begin_splitter_mouse_down(vec![0], true, (100.0, 50.0), 0.5);
        let r1 = update_splitter_from_mouse((150.0, 50.0)).unwrap();
        assert!((r1 - 0.55).abs() < 1e-4, "linear 50px/1000px = +0.05, got {}", r1);
        let r2 = update_splitter_from_mouse((151.0, 50.0)).unwrap();
        assert!(r2 > r1, "no deadband: +1px must change ratio");
        end_splitter_drag();
        assert!(update_splitter_from_mouse((200.0, 50.0)).is_none(), "no drag state after release");
    }

    #[test]
    fn splitter_guards_non_finite_span_ratio_and_mouse() {
        register_split_span(&[9], f32::NAN);
        register_split_span(&[9], f32::INFINITY);
        begin_splitter_mouse_down(vec![9], true, (f32::NAN, 0.0), f32::NAN);
        let r_nan = update_splitter_from_mouse((f32::NAN, 0.0)).unwrap();
        assert!(r_nan.is_finite() && (0.12..=0.88).contains(&r_nan));
        let r_ok = update_splitter_from_mouse((80.0, 0.0)).unwrap();
        assert!(r_ok.is_finite() && (0.12..=0.88).contains(&r_ok));
        end_splitter_drag();
    }
}

#[cfg(all(test, feature = "test-support"))]
#[path = "e2e_drag_tests.rs"]
mod e2e_drag_tests;
