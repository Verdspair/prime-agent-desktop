//! Bridge between `crate::state::TileNode` / `PrimeAgentApp` and the pure PaneDock Reducer.
//! Keeps `PrimeAgentApp.sessions`, `agent_idx` on untouched leaves, bindings and tool tabs intact.

use super::geometry::{compute_layout, Point2, Rect};
use super::tree::RatioBounds;
use super::tree::{
    reduce, Direction, DropEdge, LeafData, Node, PaneCommand,
};
use super::{DragState, PaneDockController};
use crate::agent_gui::{LayoutHistoryEntry, LayoutSnapshot, LAYOUT_HISTORY_DEPTH};
use crate::state::{PaneType, PrimeAgentApp, TileNode};
use gpui_kit::{Context, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Window};

#[derive(Clone, Debug, PartialEq)]
pub struct PaneMeta {
    pub pane_type: PaneType,
    pub agent_idx: usize,
}

pub fn from_tile_node(n: &TileNode) -> Node<PaneMeta> {
    match n {
        TileNode::Leaf { id, pane_type, agent_idx } => Node::Leaf(LeafData {
            id: id.clone(),
            payload: PaneMeta { pane_type: pane_type.clone(), agent_idx: *agent_idx },
        }),
        TileNode::Split { horizontal, ratio, first, second } => Node::Split {
            direction: if *horizontal { Direction::Horizontal } else { Direction::Vertical },
            ratio: *ratio,
            before: Box::new(from_tile_node(first)),
            after: Box::new(from_tile_node(second)),
        },
    }
}

pub fn to_tile_node(n: &Node<PaneMeta>) -> TileNode {
    match n {
        Node::Leaf(l) => TileNode::Leaf {
            id: l.id.clone(),
            pane_type: l.payload.pane_type.clone(),
            agent_idx: l.payload.agent_idx,
        },
        Node::Split { direction, ratio, before, after } => TileNode::Split {
            horizontal: *direction == Direction::Horizontal,
            ratio: *ratio,
            first: Box::new(to_tile_node(before)),
            second: Box::new(to_tile_node(after)),
        },
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn push_host_history(app: &mut PrimeAgentApp, kind: &str, actor: &str, before: LayoutSnapshot) {
    app.layout_history.push(LayoutHistoryEntry {
        undo_token: format!("pane-dock-{}-{}", kind, now_ms()),
        actor: actor.to_string(),
        kind: kind.to_string(),
        timestamp_ms: now_ms(),
        before,
    });
    while app.layout_history.len() > LAYOUT_HISTORY_DEPTH {
        app.layout_history.remove(0);
    }
}

impl PrimeAgentApp {
    /// Unified command entry for buttons, keyboard shortcuts and model `gui.pane.*` calls.
    /// Replaces the body of `GuiCommand::MovePane` / `SplitPane` layout math calls.
    pub fn dock_apply_command(
        &mut self,
        cmd: PaneCommand<PaneMeta>,
        kind: &str,
        actor: &str,
        cx: &mut Context<PrimeAgentApp>,
    ) -> bool {
        self.dock_apply_command_opts(cmd, kind, actor, true, cx)
    }

    /// Same as `dock_apply_command`, with explicit control over whether this method pushes an Undo entry.
    /// `agent_gui::execute_gui_command` passes `record_history = false` because its outer wrapper already
    /// records one `LayoutSnapshot` (containing both `tree` and `zoomed_leaf`) per successful command.
    pub fn dock_apply_command_opts(
        &mut self,
        cmd: PaneCommand<PaneMeta>,
        kind: &str,
        actor: &str,
        record_history: bool,
        cx: &mut Context<PrimeAgentApp>,
    ) -> bool {
        let mut pd = std::mem::take(&mut self.pane_dock);
        pd.cancel_active_drag(self, cx);
        self.pane_dock = pd;
        let before = LayoutSnapshot::capture(self);
        let closed_leaf = match &cmd {
            PaneCommand::ClosePane { leaf_id } => Some(leaf_id.clone()),
            _ => None,
        };
        let mut ntree = from_tile_node(&self.bundle.trees[self.preset_idx]);
        let mut zoom = self.zoomed_leaf.clone();
        let res = reduce(&mut ntree, &mut zoom, cmd, RatioBounds::default());
        if res.changed {
            let removed_lid = closed_leaf;
            if let Some(ref lid) = removed_lid {
                self.locked_leaves.remove(lid);
                self.leaf_locked_agents.remove(lid);
                self.leaf_tool_tabs.remove(lid);
            }
            self.bundle.trees[self.preset_idx] = to_tile_node(&ntree);
            if let Some(lid) = removed_lid {
                crate::components::pane_local_state::clear_pane_local_ui(&lid);
                self.prune_orphaned_pane_local_state();
            }
            self.zoomed_leaf = zoom;
            if record_history {
                push_host_history(self, kind, actor, before);
            }
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Convenience wrapper matching `GuiCommand::MovePane` wire params (`left`/`right`/`top`/`bottom`/`center`).
    pub fn dock_move_pane_by_edge(
        &mut self,
        src_id: &str,
        target_id: &str,
        edge: DropEdge,
        actor: &str,
        cx: &mut Context<PrimeAgentApp>,
    ) -> bool {
        self.dock_move_pane_by_edge_opts(src_id, target_id, edge, actor, true, cx)
    }

    pub fn dock_move_pane_by_edge_opts(
        &mut self,
        src_id: &str,
        target_id: &str,
        edge: DropEdge,
        actor: &str,
        record_history: bool,
        cx: &mut Context<PrimeAgentApp>,
    ) -> bool {
        self.dock_apply_command_opts(
            PaneCommand::DockPane {
                src_leaf_id: src_id.to_string(),
                target_leaf_id: target_id.to_string(),
                edge,
                ratio: 0.5,
            },
            "move_pane",
            actor,
            record_history,
            cx,
        )
    }
}

impl PaneDockController {
    /// Update cached labels from current session data without mutating any layout state.
    pub fn refresh_titles(&mut self, app: &PrimeAgentApp) {
        self.pane_titles.clear();
        let tree = &app.bundle.trees[app.preset_idx];
        for lid in super::tree::collect_leaf_ids(&from_tile_node(tree)) {
            let agent_idx = app.bound_agent(&lid, 0);
            let name = app.sessions.get(agent_idx).map(|s| s.name.clone()).unwrap_or_else(|| lid.clone());
            self.pane_titles.insert(lid, name);
        }
    }

    /// Called from `Window::on_mouse_event` (`MouseDownEvent`, Capture phase).
    /// `inside_body_drop_allowed` is precomputed policy (e.g. from pane-defaults).
    pub fn gpui_mouse_down(
        &mut self,
        app: &mut PrimeAgentApp,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<PrimeAgentApp>,
    ) -> bool {
        if ev.button != MouseButton::Left {
            return false;
        }
        let mp = Point2::new(f32::from(ev.position.x), f32::from(ev.position.y));
        let Some(root_b) = self.root_rect() else { return false; };
        let ntree = from_tile_node(&app.bundle.trees[app.preset_idx]);

        // 1. Splitter hit test always takes priority over pane drags.
        let gap = self.gap_px;
        let layout = compute_layout(&ntree, root_b, gap);
        let slop = 2.0;
        if let Some(bar) = layout.bars.iter().rev().find(|b| {
            let r = b.bar_bounds;
            match b.direction {
                Direction::Horizontal => mp.x >= r.x - slop && mp.x <= r.right() + slop && mp.y >= r.y && mp.y <= r.bottom(),
                Direction::Vertical => mp.x >= r.x && mp.x <= r.right() && mp.y >= r.y - slop && mp.y <= r.bottom() + slop,
            }
        }) {
            if ev.click_count >= 2 {
                self.drag_state = DragState::Idle;
                let before = LayoutSnapshot::capture(app);
                let mut ntree2 = from_tile_node(&app.bundle.trees[app.preset_idx]);
                let mut zoom2 = app.zoomed_leaf.clone();
                let res = reduce(
                    &mut ntree2, &mut zoom2,
                    PaneCommand::EqualizeSplit { split_id: bar.split_id.clone() },
                    RatioBounds::default(),
                );
                if res.changed {
                    app.bundle.trees[app.preset_idx] = to_tile_node(&ntree2);
                    app.zoomed_leaf = zoom2;
                    push_host_history(app, "equalize_split", "human", before);
                    cx.notify();
                }
                cx.stop_propagation();
                return true;
            }
            self.drag_before_snapshot = Some(LayoutSnapshot::capture(app));
            self.drag_state = DragState::Splitter {
                split_id: bar.split_id.clone(),
                direction: bar.direction,
                start_mouse: mp,
                start_ratio: bar.ratio,
                inner_axis_span_px: bar.axis_span_px,
                moved: false,
            };
            // Unzoom immediately when user grabs a splitter on a visible tree; if zoomed, unzoom so geometry is real.
            if app.zoomed_leaf.is_some() {
                app.zoomed_leaf = None;
            }
            cx.stop_propagation();
            cx.notify();
            let _ = window;
            return true;
        }

        // 2. Pane header drag handle hit test via element id convention: `pane-head-drag-<leaf_id>`.
        // Handled by lightweight `.on_mouse_down` on header spacer via `gpui_begin_pane_header_mouse_down`,
        // which delegates to `gpui_begin_pane_drag(app, leaf_id, mp, window, cx)` below.
        false
    }

    pub fn gpui_begin_pane_drag(
        &mut self,
        app: &mut PrimeAgentApp,
        leaf_id: &str,
        mp: Point2,
        cx: &mut Context<PrimeAgentApp>,
    ) {
        if !self.is_idle() {
            return;
        }
        self.drag_before_snapshot = Some(LayoutSnapshot::capture(app));
        self.drag_state = DragState::PaneArmed { src_leaf_id: leaf_id.to_string(), start_mouse: mp };
        cx.stop_propagation();
    }

    pub fn gpui_mouse_move(
        &mut self,
        app: &mut PrimeAgentApp,
        ev: &MouseMoveEvent,
        cx: &mut Context<PrimeAgentApp>,
    ) -> bool {
        // Lost mouse-up recovery: `pressed_button == None` means no button is held any more.
        if ev.pressed_button != Some(MouseButton::Left) {
            return self.gpui_lost_button_reset(app, cx);
        }
        let mp = Point2::new(f32::from(ev.position.x), f32::from(ev.position.y));
        let Some(root_b) = self.root_rect() else { return false; };
        let mut ntree = from_tile_node(&app.bundle.trees[app.preset_idx]);
        let mut zoom = app.zoomed_leaf.clone();
        let cfg = self.config;
        let (nd, changed_live) = match &self.drag_state {
            DragState::Idle => return false,
            DragState::Splitter { split_id, direction, start_mouse, start_ratio, inner_axis_span_px, moved } => {
                let r = super::geometry::ratio_from_mouse_delta(
                    *start_ratio, *start_mouse, mp, *direction, *inner_axis_span_px, cfg.ratio_bounds(),
                );
                let res = reduce(
                    &mut ntree, &mut zoom,
                    PaneCommand::ResizeSplit {
                        split_id: split_id.clone(), ratio: r, inner_axis_span_px: Some(*inner_axis_span_px),
                    },
                    RatioBounds { min: 0.12, max: 0.88, min_leaf_px: cfg.min_leaf_px },
                );
                (DragState::Splitter {
                    split_id: split_id.clone(), direction: *direction, start_mouse: *start_mouse,
                    start_ratio: *start_ratio, inner_axis_span_px: *inner_axis_span_px,
                    moved: *moved || res.changed,
                }, res.changed)
            }
            DragState::PaneArmed { src_leaf_id, start_mouse } => {
                if mp.distance(*start_mouse) < cfg.pane_drag_threshold_px {
                    return false;
                }
                // Unzoom on first move so drop targets are visible and hit-tested against the real full tree.
                let unzoom = app.zoomed_leaf.is_some();
                if unzoom { app.zoomed_leaf = None; }
                let target = super::geometry::hit_test_drop(
                    &compute_layout(&ntree, root_b, self.gap_px), &ntree, src_leaf_id, mp,
                    &cfg.zone_config(), cfg.ratio_bounds(), None,
                );
                (DragState::PaneDragging { src_leaf_id: src_leaf_id.clone(), mouse: mp, target }, true)
            }
            DragState::PaneDragging { src_leaf_id, target, .. } => {
                let prev = target.as_ref().map(|t| (t.target_leaf_id.as_str(), t.edge));
                let new_target = super::geometry::hit_test_drop(
                    &compute_layout(&ntree, root_b, self.gap_px), &ntree, src_leaf_id, mp,
                    &cfg.zone_config(), cfg.ratio_bounds(), prev,
                );
                (DragState::PaneDragging { src_leaf_id: src_leaf_id.clone(), mouse: mp, target: new_target }, true)
            }
        };
        self.drag_state = nd;
        if changed_live {
            if let DragState::Splitter { .. } = self.drag_state {
                app.bundle.trees[app.preset_idx] = to_tile_node(&ntree);
            }
            cx.notify();
        }
        true
    }

    fn gpui_lost_button_reset(&mut self, app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> bool {
        if self.is_idle() {
            return false;
        }
        // Never commit on lost button: revert to start-of-gesture snapshot so tree and ratio are clean.
        if let Some(snap) = self.drag_before_snapshot.take() {
            snap.apply(app);
        }
        self.drag_state = DragState::Idle;
        cx.notify();
        true
    }

    pub fn gpui_mouse_up(
        &mut self,
        app: &mut PrimeAgentApp,
        ev: &MouseUpEvent,
        cx: &mut Context<PrimeAgentApp>,
    ) -> bool {
        if ev.button != MouseButton::Left || self.is_idle() {
            return false;
        }
        let up_pos = Point2::new(f32::from(ev.position.x), f32::from(ev.position.y));
        let outside_window = match self.root_rect() {
            Some(rb) => up_pos.x < rb.x - 2.0 || up_pos.x > rb.right() + 2.0 || up_pos.y < rb.y - 2.0 || up_pos.y > rb.bottom() + 2.0,
            None => false,
        };
        let state = std::mem::replace(&mut self.drag_state, DragState::Idle);
        let before_snap = self.drag_before_snapshot.take();
        // Release outside the window never commits a layout change: revert cleanly.
        if outside_window {
            if let Some(snap) = before_snap {
                snap.apply(app);
            }
            cx.notify();
            cx.stop_propagation();
            return true;
        }
        match state {
            DragState::Splitter { moved, .. } => {
                if moved {
                    if let Some(before) = before_snap {
                        push_host_history(app, "resize_split", "human", before);
                    }
                    cx.notify();
                    return true;
                }
            }
            DragState::PaneDragging { src_leaf_id, target, .. } => {
                if let (Some(t), Some(before)) = (target, before_snap) {
                    if t.target_leaf_id != src_leaf_id {
                        let mut ntree = from_tile_node(&app.bundle.trees[app.preset_idx]);
                        let mut zoom = app.zoomed_leaf.clone();
                        let res = reduce(
                            &mut ntree, &mut zoom,
                            PaneCommand::DockPane {
                                src_leaf_id: src_leaf_id.clone(),
                                target_leaf_id: t.target_leaf_id,
                                edge: t.edge,
                                ratio: 0.5,
                            },
                            RatioBounds::default(),
                        );
                        if res.changed {
                            app.bundle.trees[app.preset_idx] = to_tile_node(&ntree);
                            app.zoomed_leaf = zoom;
                            push_host_history(app, "move_pane", "human", before);
                            cx.notify();
                            cx.stop_propagation(); // suppress post-drag click on header buttons (anti-misdrop)
                            return true;
                        }
                    }
                }
            }
            DragState::PaneArmed { .. } | DragState::Idle => {}
        }
        cx.notify();
        false
    }

    fn root_rect(&self) -> Option<Rect> {
        if self.root_bounds.w > 1.0 && self.root_bounds.h > 1.0 {
            Some(self.root_bounds)
        } else {
            None
        }
    }
}

impl PrimeAgentApp {
    /// Safe wrapper to cancel active pane dock gesture from root `on_key_down` or `handle_escape_real` without double-borrow.
    /// Start a header-handle pane drag gesture without double-borrowing `self.pane_dock`.
    pub fn begin_pane_dock_header_drag(&mut self, leaf_id: &str, mp: Point2, cx: &mut Context<PrimeAgentApp>) {
        let mut pd = std::mem::take(&mut self.pane_dock);
        pd.gpui_begin_pane_drag(self, leaf_id, mp, cx);
        self.pane_dock = pd;
    }

    pub fn escape_pane_dock(&mut self, cx: &mut Context<PrimeAgentApp>) -> bool {
        let mut pd = std::mem::take(&mut self.pane_dock);
        let handled = pd.handle_escape(self, cx);
        self.pane_dock = pd;
        handled
    }
}
