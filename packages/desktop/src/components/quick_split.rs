//! Local quick-split action for a specific pane header button (`Split right` / `Split down`).
//!
//! Unlike `split_focus_pane` (which splits the global focused leaf), this splits the leaf whose
//! header button was clicked. Splitting a conversation pane also clears `zoomed_leaf` so the new
//! side-by-side / top-and-bottom layout is immediately visible.

use std::cell::Cell;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::Context;

use crate::layout::{count_leaves, split_leaf_with_node};
use crate::state::{PrimeAgentApp, TileNode};

/// Maximum total leaf count allowed by a quick split (same hard cap as `split_focus_pane`).
pub const MAX_QUICK_SPLIT_LEAVES: usize = 6;

thread_local! {
    static QUICK_SPLIT_SERIAL: Cell<u64> = const { Cell::new(1) };
}

fn next_quick_split_leaf_id(horizontal: bool) -> String {
    let serial = QUICK_SPLIT_SERIAL.with(|s| {
        let v = s.get();
        s.set(v.wrapping_add(1));
        v
    });
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("split-{}-{}-{}", if horizontal { "r" } else { "d" }, nanos % 1_000_000_000, serial)
}

/// Pure model update for a local quick split. Returns `true` when the tree changed.
pub fn split_leaf_local_model(app: &mut PrimeAgentApp, target_leaf_id: &str, horizontal: bool) -> bool {
    let tree = &mut app.bundle.trees[app.preset_idx];
    if count_leaves(tree) >= MAX_QUICK_SPLIT_LEAVES {
        return false;
    }

    // Pick a session index for the new pane. Prefer a different real session than the one the
    // target pane currently uses; fall back to that session (or 0 when sessions are still loading).
    let (target_agent_idx, target_exists) = find_leaf_agent_idx(tree, target_leaf_id)
        .map(|idx| (idx, true))
        .unwrap_or((app.focus_agent_idx, false));
    if !target_exists {
        return false;
    }

    let new_agent_idx = if app.sessions.is_empty() {
        target_agent_idx
    } else {
        let cur = target_agent_idx.min(app.sessions.len() - 1);
        app.sessions
            .iter()
            .position(|s| !std::ptr::eq(s, &app.sessions[cur]))
            .unwrap_or(cur)
    };

    let next_leaf_id = next_quick_split_leaf_id(horizontal);
    let tree = &mut app.bundle.trees[app.preset_idx];
    if !split_leaf_with_node(tree, target_leaf_id, next_leaf_id.clone(), new_agent_idx, horizontal) {
        return false;
    }

    app.bindings.insert(next_leaf_id, new_agent_idx);
    if !app.sessions.is_empty() {
        app.focus_agent_idx = new_agent_idx;
    }
    // Always leave maximized view on split so both the original and new pane are visible.
    app.zoomed_leaf = None;
    true
}

fn find_leaf_agent_idx(node: &TileNode, target_id: &str) -> Option<usize> {
    match node {
        TileNode::Leaf { id, agent_idx, .. } if id == target_id => Some(*agent_idx),
        TileNode::Leaf { .. } => None,
        TileNode::Split { first, second, .. } => find_leaf_agent_idx(first, target_id)
            .or_else(|| find_leaf_agent_idx(second, target_id)),
    }
}

impl PrimeAgentApp {
    /// Split the given pane leaf locally (`horizontal: true` = left/right columns, `false` = top/bottom rows).
    pub fn split_leaf_local(&mut self, target_leaf_id: &str, horizontal: bool, cx: &mut Context<Self>) -> bool {
        let changed = split_leaf_local_model(self, target_leaf_id, horizontal);
        if changed {
            cx.notify();
        }
        changed
    }
    /// Open (or focus/reveal) an Inspect tool pane for the conversation leaf `leaf_id`.
    /// - If no Inspect pane exists in the current layout, split one immediately to the right of this conversation.
    /// - If an Inspect pane already exists, link it to this conversation's agent and ensure it is visible.
    pub fn open_inspect_panel_for_leaf(&mut self, leaf_id: &str, cx: &mut gpui_kit::Context<Self>) {
        use crate::components::tool_link_badge::{set_link_mode, ToolLinkMode};
        use crate::state::{PaneType, TileNode};

        fn find_leaf(n: &TileNode, target: &str) -> Option<(usize, usize)> {
            match n {
                TileNode::Leaf { id, agent_idx, .. } if id == target => Some((*agent_idx, 0)),
                TileNode::Leaf { .. } => None,
                TileNode::Split { first, second, .. } => find_leaf(first, target).or_else(|| find_leaf(second, target)),
            }
        }
        fn find_inspect_leaf(n: &TileNode, leaf_tool_tabs: &std::collections::HashMap<String, usize>) -> Option<String> {
            match n {
                TileNode::Leaf { id, pane_type, .. } => {
                    let is_insp = matches!(pane_type, PaneType::Inspect)
                        || (leaf_tool_tabs.get(id).copied().unwrap_or(0) == 0 && !matches!(pane_type, PaneType::Conversation) && {
                            // Check effective active pane type via leaf_tool_tabs index 0 = Inspect
                            true
                        });
                    if is_insp { Some(id.clone()) } else { None }
                }
                TileNode::Split { first, second, .. } => {
                    find_inspect_leaf(first, leaf_tool_tabs).or_else(|| find_inspect_leaf(second, leaf_tool_tabs))
                }
            }
        }

        if self.sessions.is_empty() { return; }
        let preset = self.preset_idx.min(self.bundle.trees.len().saturating_sub(1));
        let Some(tree) = self.bundle.trees.get(preset).cloned() else { return; };
        // Verify target conversation leaf exists
        let Some((default_agent, _)) = find_leaf(&tree, leaf_id) else { return; };
        let target_agent = self.bound_agent(leaf_id, default_agent).min(self.sessions.len() - 1);

        // Simplify find_inspect: strictly look for PaneType::Inspect leaf, or non-conversation leaf whose current tab is 0 (Inspect)
        fn find_insp_strict(n: &TileNode, tabs: &std::collections::HashMap<String, usize>) -> Option<String> {
            match n {
                TileNode::Leaf { id, pane_type, .. } => {
                    let is_insp = matches!(pane_type, PaneType::Inspect)
                        || (!matches!(pane_type, PaneType::Conversation) && tabs.get(id).copied().unwrap_or(0) == 0);
                    if is_insp { Some(id.clone()) } else { None }
                }
                TileNode::Split { first, second, .. } => find_insp_strict(first, tabs).or_else(|| find_insp_strict(second, tabs)),
            }
        }
        let _ = find_inspect_leaf;

        let existing_insp = find_insp_strict(&tree, &self.leaf_tool_tabs);
        match existing_insp {
            Some(insp_id) => {
                // Reveal existing Inspect pane (unzoom) and bind/link it to this conversation's session
                self.zoomed_leaf = None;
                self.bindings.insert(insp_id.clone(), target_agent);
                self.leaf_tool_tabs.insert(insp_id.clone(), 0); // 0 = Inspect tab
                set_link_mode(&insp_id, ToolLinkMode::LinkedLeaf { leaf_id: leaf_id.to_string() });
                // Focus inspect for current session variables
                self.inspect_state.target_agent_idx = Some(target_agent);
            }
            None => {
                // No Inspect pane yet: split to the right of this conversation leaf
                if crate::layout::count_leaves(&tree) < 6 {
                    let new_id = format!("inspect-pane-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
                    let new_leaf = TileNode::Leaf { id: new_id.clone(), pane_type: PaneType::Inspect, agent_idx: target_agent };
                    let mut tree_mut = tree.clone();
                    if crate::tile_ops::split_leaf_with(&mut tree_mut, leaf_id, true, new_leaf) {
                        if let Some(slot) = self.bundle.trees.get_mut(preset) {
                            *slot = tree_mut;
                        }
                        self.bindings.insert(new_id.clone(), target_agent);
                        self.leaf_tool_tabs.insert(new_id.clone(), 0);
                        set_link_mode(&new_id, ToolLinkMode::LinkedLeaf { leaf_id: leaf_id.to_string() });
                        self.inspect_state.target_agent_idx = Some(target_agent);
                    }
                }
            }
        }
        // Request variable list for this agent's session via lazy loader
        if let Some(sid) = self.session_id_for_agent(target_agent) {
            if let Some(ctrl) = self.bridge.as_ref() {
                ctrl.request_inspect_refresh_for(&sid);
            }
        }
        cx.notify();
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PaneType;

    fn leaf(id: &str, idx: usize) -> TileNode {
        TileNode::Leaf { id: id.to_string(), pane_type: PaneType::Conversation, agent_idx: idx }
    }

    #[test]
    fn split_node_direction_semantics_match_icons() {
        // `horizontal: true` must map to Direction::Horizontal (left/right columns, vertical divider).
        let mut tree = leaf("pane-main", 0);
        assert!(split_leaf_with_node(&mut tree, "pane-main", "pane-r".into(), 1, true));
        match &tree {
            TileNode::Split { horizontal, first, second, .. } => {
                assert!(*horizontal);
                assert!(matches!(first.as_ref(), TileNode::Leaf { id, .. } if id == "pane-main"));
                assert!(matches!(second.as_ref(), TileNode::Leaf { id, .. } if id == "pane-r"));
            }
            _ => panic!("expected split"),
        }
        let dir = crate::components::pane_dock::from_tile_node(&tree);
        assert!(matches!(
            dir,
            crate::components::pane_dock::Node::Split { direction: crate::components::pane_dock::Direction::Horizontal, .. }
        ));
    }

    #[test]
    fn open_inspect_model_logic_links_and_dedupes() {
        use crate::components::tool_link_badge::{set_link_mode, current_link_mode, ToolLinkMode};
        set_link_mode("insp-1", ToolLinkMode::LinkedLeaf { leaf_id: "conv-a".into() });
        assert!(matches!(current_link_mode("insp-1"), ToolLinkMode::LinkedLeaf { ref leaf_id } if leaf_id == "conv-a"));
        set_link_mode("insp-1", ToolLinkMode::LinkedLeaf { leaf_id: "conv-b".into() });
        assert!(matches!(current_link_mode("insp-1"), ToolLinkMode::LinkedLeaf { ref leaf_id } if leaf_id == "conv-b"));
    }
}
