//! Pure state machine for PaneDockController (Idle / Armed / Dragging for both splitters and panes).
//! In production `controller.rs` wraps this state machine and converts GPUI `MouseDownEvent` /
//! `MouseMoveEvent` / `MouseUpEvent` into these pure methods. Keeping the logic pure makes 100% of
//! gesture transitions (cancel, threshold, missed mouse-up, outside release, zoom interaction) testable.

use super::geometry::{
    hit_test_drop, ratio_from_mouse_delta, DropZoneConfig, Point2, Rect,
};
use super::tree::{
    contains_leaf, reduce_with_history, LayoutHistory, Node, PaneCommand, RatioBounds, SplitId,
};

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct SplitterArmed {
    pub split_id: SplitId,
    pub direction: super::tree::Direction,
    pub start_mouse: Point2,
    pub start_ratio: f32,
    pub inner_axis_span_px: f32,
    pub pointer_inside_bar: bool,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct SplitterDragging {
    pub split_id: SplitId,
    pub direction: super::tree::Direction,
    pub start_mouse: Point2,
    pub start_ratio: f32,
    pub inner_axis_span_px: f32,
    pub last_ratio: f32,
    pub moved: bool,
    /// Snapshot recorded once per gesture in `LayoutHistory`.
    pub history_recorded: bool,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct PaneArmed {
    pub leaf_id: String,
    pub title: String,
    pub start_mouse: Point2,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct PaneDragging {
    pub src_leaf_id: String,
    pub title: String,
    pub mouse: Point2,
    pub target: Option<super::geometry::DropTarget>,
    pub gesture_id: u64,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum DockDragState {
    Idle,
    ArmedSplitter(SplitterArmed),
    DraggingSplitter(SplitterDragging),
    ArmedPane(PaneArmed),
    DraggingPane(PaneDragging),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockConfig {
    pub splitter_click_slop_px: f32,
    pub pane_drag_threshold_px: f32,
    pub gap_px: f32,
    pub edge_ratio: f32,
    pub hysteresis_px: f32,
    pub header_height_px: f32,
    pub allow_body_five_zone: bool,
    pub min_leaf_px: f32,
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            splitter_click_slop_px: 0.0, // 1:1 immediate splitter response, no deadband
            pane_drag_threshold_px: 8.0,
            gap_px: 8.0,
            edge_ratio: 0.25,
            hysteresis_px: 6.0,
            header_height_px: 32.0,
            allow_body_five_zone: true,
            min_leaf_px: 80.0,
        }
    }
}

impl DockConfig {
    pub fn ratio_bounds(&self) -> RatioBounds {
        RatioBounds { min: 0.12, max: 0.88, min_leaf_px: self.min_leaf_px }
    }

    pub fn zone_config(&self) -> DropZoneConfig {
        DropZoneConfig {
            edge_ratio: self.edge_ratio,
            hysteresis_px: self.hysteresis_px,
            header_height_px: self.header_height_px,
            allow_body_five_zone: self.allow_body_five_zone,
        }
    }
}


/// Effects returned to the GPUI shell without embedding generic `T` in the UI-facing effect type.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub enum DockShellEffect {
    None,
    Redraw,
    SplitterRatioChanged { split_id: SplitId, ratio: f32 },
    TreeChanged { structural: bool },
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct DockGestureMachine<T> {
    pub state: DockDragState,
    pub config: DockConfig,
    pub history: LayoutHistory<T>,
    gesture_seq: u64,
    click_suppress_until_seq: u64,
}

#[allow(dead_code)]
impl<T: Clone> DockGestureMachine<T> {
    pub fn new(config: DockConfig) -> Self {
        Self {
            state: DockDragState::Idle,
            config,
            history: LayoutHistory::default(),
            gesture_seq: 0,
            click_suppress_until_seq: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.state, DockDragState::Idle)
    }

    pub fn is_dragging_pane(&self) -> bool {
        matches!(self.state, DockDragState::DraggingPane(_))
    }

    pub fn is_dragging_splitter(&self) -> bool {
        matches!(self.state, DockDragState::DraggingSplitter(_))
    }

    /// Cancel any gesture with zero side effects on the tree.
    pub fn cancel(&mut self, tree: &mut Node<T>, zoom: &mut Option<String>) -> DockShellEffect {
        let mut restore_tree = None;
        let mut restore_zoom = None;
        if let DockDragState::DraggingSplitter(sd) = &self.state {
            if sd.history_recorded && sd.moved {
                // Revert to pre-drag ratio snapshot so Escape cancels a live splitter drag cleanly.
                if let Some(entry) = self.history.peek_undo() {
                    restore_tree = Some(entry.tree.clone());
                    restore_zoom = Some(entry.zoomed_leaf.clone());
                }
            }
            if sd.history_recorded {
                // Pop the snapshot since we are reverting rather than undoing later.
                self.history.discard_last_undo();
            }
        }
        self.state = DockDragState::Idle;
        if let Some(rt) = restore_tree {
            *tree = rt;
            *zoom = restore_zoom.unwrap_or(None);
            return DockShellEffect::TreeChanged { structural: false };
        }
        DockShellEffect::Redraw
    }

    pub fn begin_splitter_mouse_down(
        &mut self,
        split_id: SplitId,
        mouse: Point2,
        direction: super::tree::Direction,
        current_ratio: f32,
        inner_axis_span_px: f32,
    ) -> DockShellEffect {
        self.gesture_seq = self.gesture_seq.wrapping_add(1);
        self.click_suppress_until_seq = self.gesture_seq.wrapping_add(1);
        self.state = DockDragState::ArmedSplitter(SplitterArmed {
            split_id,
            direction,
            start_mouse: mouse,
            start_ratio: current_ratio,
            inner_axis_span_px,
            pointer_inside_bar: true,
        });
        DockShellEffect::Redraw
    }

    pub fn begin_pane_mouse_down(&mut self, leaf_id: &str, title: &str, mouse: Point2) -> DockShellEffect {
        if self.is_active() {
            return DockShellEffect::None;
        }
        self.gesture_seq = self.gesture_seq.wrapping_add(1);
        self.click_suppress_until_seq = self.gesture_seq.wrapping_add(1);
        self.state = DockDragState::ArmedPane(PaneArmed {
            leaf_id: leaf_id.to_string(),
            title: title.to_string(),
            start_mouse: mouse,
        });
        DockShellEffect::Redraw
    }

    pub fn mouse_move(
        &mut self,
        tree: &mut Node<T>,
        zoom: &mut Option<String>,
        mouse: Point2,
        left_button_held: bool,
        root_bounds: Rect,
    ) -> DockShellEffect {
        if !left_button_held {
            // Lost mouse-up recovery: if OS lost button state (Alt-Tab, release outside window), reset now.
            return self.recover_lost_button(tree, zoom);
        }
        let cfg = self.config;
        match &self.state {
            DockDragState::Idle => DockShellEffect::None,
            DockDragState::ArmedSplitter(sa) => {
                let sa = sa.clone();
                self.history.record("human.resize_split", "human", tree, zoom);
                let history_snapshot_taken = true;
                let r = ratio_from_mouse_delta(
                    sa.start_ratio, sa.start_mouse, mouse, sa.direction,
                    sa.inner_axis_span_px, cfg.ratio_bounds(),
                );
                let eff_sid = sa.split_id.clone();
                self.state = DockDragState::DraggingSplitter(SplitterDragging {
                    split_id: sa.split_id.clone(),
                    direction: sa.direction,
                    start_mouse: sa.start_mouse,
                    start_ratio: sa.start_ratio,
                    inner_axis_span_px: sa.inner_axis_span_px,
                    last_ratio: r,
                    moved: (mouse.distance(sa.start_mouse) > 0.0),
                    history_recorded: history_snapshot_taken,
                });
                let _ = reduce_with_history(
                    tree, zoom, &mut self.history,
                    PaneCommand::ResizeSplit {
                        split_id: sa.split_id.clone(), ratio: r, inner_axis_span_px: Some(sa.inner_axis_span_px),
                    },
                    cfg.ratio_bounds(), "human.resize_split", "human", false,
                );
                DockShellEffect::SplitterRatioChanged { split_id: eff_sid, ratio: r }
            }
            DockDragState::DraggingSplitter(sd) => {
                let sd = sd.clone();
                let r = ratio_from_mouse_delta(
                    sd.start_ratio, sd.start_mouse, mouse, sd.direction,
                    sd.inner_axis_span_px, cfg.ratio_bounds(),
                );
                let res = reduce_with_history(
                    tree, zoom, &mut self.history,
                    PaneCommand::ResizeSplit {
                        split_id: sd.split_id.clone(), ratio: r, inner_axis_span_px: Some(sd.inner_axis_span_px),
                    },
                    cfg.ratio_bounds(), "human.resize_split", "human", false,
                );
                let eff_sid = sd.split_id.clone();
                self.state = DockDragState::DraggingSplitter(SplitterDragging { last_ratio: r, moved: true, ..sd });
                if res.changed {
                    DockShellEffect::SplitterRatioChanged { split_id: eff_sid, ratio: r }
                } else {
                    DockShellEffect::None
                }
            }
            DockDragState::ArmedPane(pa) => {
                if mouse.distance(pa.start_mouse) < cfg.pane_drag_threshold_px {
                    return DockShellEffect::None;
                }
                let pa = pa.clone();
                let gid = self.gesture_seq;
                let prev_target = None;
                let target = {
                    let layout = super::geometry::compute_layout(tree, root_bounds, cfg.gap_px);
                    hit_test_drop(&layout, tree, &pa.leaf_id, mouse, &cfg.zone_config(), cfg.ratio_bounds(), prev_target)
                };
                self.state = DockDragState::DraggingPane(PaneDragging {
                    src_leaf_id: pa.leaf_id,
                    title: pa.title,
                    mouse,
                    target,
                    gesture_id: gid,
                });
                DockShellEffect::Redraw
            }
            DockDragState::DraggingPane(pd) => {
                let pd = pd.clone();
                let prev_edge = pd.target.as_ref().map(|t| (t.target_leaf_id.as_str(), t.edge));
                let layout = super::geometry::compute_layout(tree, root_bounds, cfg.gap_px);
                let target = hit_test_drop(
                    &layout, tree, &pd.src_leaf_id, mouse, &cfg.zone_config(), cfg.ratio_bounds(), prev_edge,
                );
                self.state = DockDragState::DraggingPane(PaneDragging {
                    src_leaf_id: pd.src_leaf_id,
                    title: pd.title,
                    mouse,
                    target,
                    gesture_id: pd.gesture_id,
                });
                DockShellEffect::Redraw
            }
        }
    }

    pub fn mouse_up(&mut self, tree: &mut Node<T>, zoom: &mut Option<String>, mouse: Point2, root_bounds: Rect) -> DockShellEffect {
        // Refresh drop target for the exact release position (release may happen without a final move event).
        if let Some((src, title, prev_target, gid)) = match &self.state {
            DockDragState::DraggingPane(pd) => Some((pd.src_leaf_id.clone(), pd.title.clone(), pd.target.as_ref().map(|t| (t.target_leaf_id.clone(), t.edge)), pd.gesture_id)),
            _ => None,
        } {
            // Use a non-None previous edge only if same leaf; recompute on immutable snapshot of current tree (drag never mutates tree).
            let layout = super::geometry::compute_layout(tree, root_bounds, self.config.gap_px);
            let prev_ref = prev_target.as_ref().map(|(id, e)| (id.as_str(), *e));
            let fresh = hit_test_drop(&layout, tree, &src, mouse, &self.config.zone_config(), self.config.ratio_bounds(), prev_ref);
            let _ = (&title, gid);
            self.state = DockDragState::DraggingPane(PaneDragging { src_leaf_id: src, title, mouse, target: fresh, gesture_id: gid });
        }
        match std::mem::replace(&mut self.state, DockDragState::Idle) {
            DockDragState::Idle => DockShellEffect::None,
            DockDragState::ArmedSplitter(_) | DockDragState::ArmedPane(_) => {
                // Click without drag: nothing to commit, tree unchanged.
                DockShellEffect::None
            }
            DockDragState::DraggingSplitter(sd) => {
                if !sd.moved {
                    self.history.discard_last_undo();
                }
                DockShellEffect::TreeChanged { structural: false }
            }
            DockDragState::DraggingPane(mut pd) => {
                let _ = mouse;
                if let Some(t) = pd.target.take() {
                    let cfg = self.config;
                    let res = reduce_with_history(
                        tree, zoom, &mut self.history,
                        PaneCommand::DockPane {
                            src_leaf_id: pd.src_leaf_id,
                            target_leaf_id: t.target_leaf_id.clone(),
                            edge: t.edge,
                            ratio: 0.5,
                        },
                        cfg.ratio_bounds(), "human.dock_pane", "human", true,
                    );
                    if res.changed {
                        return DockShellEffect::TreeChanged { structural: res.structural_changed };
                    }
                }
                DockShellEffect::None
            }
        }
    }

    /// Safety net: if a `MouseMoveEvent` arrives with `pressed_button != Some(Left)` while machine is
    /// non-Idle, finalize/cancel immediately so state never sticks.
    pub fn recover_lost_button(&mut self, tree: &mut Node<T>, zoom: &mut Option<String>) -> DockShellEffect {
        match &self.state {
            DockDragState::Idle => DockShellEffect::None,
            DockDragState::DraggingPane(pd) if pd.target.is_none() => self.cancel(tree, zoom),
            _ => self.cancel(tree, zoom),
        }
    }

    pub fn undo(&mut self, tree: &mut Node<T>, zoom: &mut Option<String>) -> DockShellEffect {
        self.state = DockDragState::Idle;
        if self.history.undo(tree, zoom) {
            DockShellEffect::TreeChanged { structural: true }
        } else {
            DockShellEffect::None
        }
    }

    pub fn redo(&mut self, tree: &mut Node<T>, zoom: &mut Option<String>) -> DockShellEffect {
        self.state = DockDragState::Idle;
        if self.history.redo(tree, zoom) {
            DockShellEffect::TreeChanged { structural: true }
        } else {
            DockShellEffect::None
        }
    }

    pub fn execute_command(&mut self, tree: &mut Node<T>, zoom: &mut Option<String>, cmd: PaneCommand<T>, label: &str, actor: &str) -> DockShellEffect {
        // Cancel any in-flight interactive drag before a model command mutates the tree.
        self.state = DockDragState::Idle;
        let res = reduce_with_history(
            tree, zoom, &mut self.history, cmd,
            self.config.ratio_bounds(), label, actor, true,
        );
        if res.changed {
            DockShellEffect::TreeChanged { structural: res.structural_changed }
        } else {
            DockShellEffect::None
        }
    }

    pub fn has_leaf(&self, tree: &Node<T>, id: &str) -> bool {
        contains_leaf(tree, id)
    }
}

