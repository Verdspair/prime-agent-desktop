//! Self-contained Pane Dock component (split-tree docking, splitters, zoom, drop preview and undo).
//!
//! Public surface used by the host (`prime-agent-desktop`):
//! - Field on `PrimeAgentApp`: `pub pane_dock: PaneDockController`
//! - Workspace body: `pane_dock::render_workspace(self, &tree, cx)` (renders Split tree and event/measure layer)
//! - Model/keyboard commands: `app.dock_apply_command(...)` (shares Reducer and `layout_history` with mouse drags)

pub mod drag_machine;
pub mod geometry;
pub mod tree;
pub mod bridge;
pub mod view;

#[allow(unused_imports)]
pub use bridge::{from_tile_node, to_tile_node, PaneMeta};
#[allow(unused_imports)]
pub use drag_machine::{DockConfig, DockDragState, DockGestureMachine, DockShellEffect};
#[allow(unused_imports)]
pub use geometry::{compute_layout, ComputedLayout, DropZoneConfig, Point2, Rect};
#[allow(unused_imports)]
pub use tree::{Direction, DropEdge, LeafData, Node, PaneCommand, RatioBounds, Side, SplitId};

use crate::agent_gui::LayoutSnapshot;
use crate::state::{PrimeAgentApp, TileNode};
use gpui_kit::{AnyElement, Context};

/// Component controller stored once on `PrimeAgentApp` as `pub pane_dock: PaneDockController`.
/// Holds only component-owned interaction state and transient caches; no `thread_local` and no global statics.
pub struct PaneDockController {
    pub config: DockConfig,
    pub root_bounds: Rect,
    pub gap_px: f32,
    pub drag_state: DragState,
    /// Snapshot recorded once per gesture; pushed to `app.layout_history` only when a drag actually commits.
    pub drag_before_snapshot: Option<LayoutSnapshot>,
    /// Cached pane titles for ghost label, populated at render time from `PrimeAgentApp`.
    pub pane_titles: std::collections::HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DragState {
    Idle,
    Splitter {
        split_id: SplitId,
        direction: Direction,
        start_mouse: Point2,
        start_ratio: f32,
        inner_axis_span_px: f32,
        moved: bool,
    },
    PaneArmed {
        src_leaf_id: String,
        start_mouse: Point2,
    },
    PaneDragging {
        src_leaf_id: String,
        mouse: Point2,
        target: Option<geometry::DropTarget>,
    },
}

impl Default for PaneDockController {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneDockController {
    pub fn new() -> Self {
        Self {
            config: DockConfig::default(),
            root_bounds: Rect::new(0.0, 0.0, 1200.0, 800.0),
            gap_px: 8.0,
            drag_state: DragState::Idle,
            drag_before_snapshot: None,
            pane_titles: std::collections::HashMap::new(),
        }
    }

    pub fn is_idle(&self) -> bool { matches!(self.drag_state, DragState::Idle) }

    pub fn is_dragging_splitter(&self) -> bool {
        matches!(self.drag_state, DragState::Splitter { moved: true, .. })
    }

    /// Workspace shell with Split tree, drop preview quads and window-level mouse listeners.
    pub fn render_workspace(&self, app: &PrimeAgentApp, tree: &TileNode, p: &crate::theme::ThemePalette, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
        view::render_workspace_container(app, tree, p, cx)
    }

    pub fn cancel_active_drag(&mut self, app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> bool {
        if self.is_idle() {
            return false;
        }
        if let Some(snap) = self.drag_before_snapshot.take() {
            // Revert to gesture-start tree/ratio (cancel semantics: zero persistent side effect).
            snap.apply(app);
        }
        self.drag_state = DragState::Idle;
        cx.notify();
        true
    }

    pub fn handle_escape(&mut self, app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> bool {
        self.cancel_active_drag(app, cx)
    }
}

#[cfg(test)]
mod pure_tests;

#[cfg(all(test, feature = "test-support"))]
mod gpui_tests;
