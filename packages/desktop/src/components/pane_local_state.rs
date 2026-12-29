//! Per-Pane local UI state (`leaf_id`-scoped) and shared state-layering helpers.
//!
//! Two Panes looking at the *same* session share `app.sessions[agent_idx]` (blocks,
//! streaming text, status, model, context usage), while their menus, verbosity
//! display preference, card expansion keys and scroll/follow state stay isolated
//! by `leaf_id`. State is kept in plain `thread_local` containers (mirrored by
//! non-UI callers through `verbosity_pill`) so `render()` never has to borrow the
//! app entity or read windows.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gpui_kit::ScrollHandle;

use crate::components::verbosity::Verbosity;

#[derive(Default)]
struct PaneScrollState {
    handle: Option<ScrollHandle>,
    follow_bottom: bool,
    scroll_up_intent: bool,
    last_sig: Option<usize>,
    jump_requested: bool,
}

impl PaneScrollState {
    fn fresh() -> Self {
        Self {
            handle: None,
            follow_bottom: true,
            scroll_up_intent: false,
            last_sig: None,
            jump_requested: false,
        }
    }
}

#[derive(Default)]
struct PaneLocalStore {
    verbosity_overrides: HashMap<String, Verbosity>,
    menu_open: HashMap<String, bool>,
    verb_anchors: HashMap<String, (f32, f32)>,
    #[allow(dead_code)]
    header_more_open: HashMap<String, bool>,
    scroll: HashMap<String, PaneScrollState>,
}

thread_local! {
    static PANE_LOCAL: RefCell<PaneLocalStore> = RefCell::new(PaneLocalStore::default());
}

/// Stable `card_key` for a block inside one specific Pane. Including `leaf_id`
/// guarantees `app.expanded_blocks` and card open-override maps never collide
/// across two different Panes (even when they show the same session).
#[allow(dead_code)]
pub fn pane_card_key(leaf_id: &str, block_idx: usize) -> String {
    format!("{}:{}", leaf_id, block_idx)
}

/// Effective verbosity for one Pane: explicit per-pane choice if set, otherwise
/// the global default (`app.verbosity`).
pub fn effective_verbosity_for(leaf_id: &str, global_default: Verbosity) -> Verbosity {
    PANE_LOCAL.with(|s| {
        s.borrow()
            .verbosity_overrides
            .get(leaf_id)
            .copied()
            .unwrap_or(global_default)
    })
}

#[allow(dead_code)]
pub fn verbosity_override_for(leaf_id: &str) -> Option<Verbosity> {
    PANE_LOCAL.with(|s| s.borrow().verbosity_overrides.get(leaf_id).copied())
}

/// Set a Pane's independent verbosity preference and close its menu.
/// Returns the effective verbosity for that Pane.
pub fn set_verbosity_for_leaf(leaf_id: &str, verbosity: Verbosity) -> Verbosity {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        store.verbosity_overrides.insert(leaf_id.to_string(), verbosity);
        store.menu_open.insert(leaf_id.to_string(), false);
    });
    verbosity
}

/// Follow global verbosity again (clears the per-pane override).
#[allow(dead_code)]
pub fn clear_verbosity_override(leaf_id: &str) {
    PANE_LOCAL.with(|s| {
        s.borrow_mut().verbosity_overrides.remove(leaf_id);
    });
}

/// Global `Ctrl+O` / global verbosity sync policy:
/// Global `app.verbosity` advances to `new_global`; Panes with an explicit
/// override keep their independent display choice, while un-overridden Panes
/// follow `new_global` automatically. Returns `new_global`.
#[allow(dead_code)]
pub fn sync_global_verbosity(new_global: Verbosity) -> Verbosity {
    new_global
}

/// Check whether a global `Ctrl+O` cycle applies to `leaf_id` (true when the Pane
/// has no explicit per-pane verbosity override).
#[allow(dead_code)]
pub fn pane_follows_global_verbosity(leaf_id: &str) -> bool {
    verbosity_override_for(leaf_id).is_none()
}

pub fn is_verbosity_menu_open_for(leaf_id: &str) -> bool {
    PANE_LOCAL.with(|s| {
        s.borrow()
            .menu_open
            .get(leaf_id)
            .copied()
            .unwrap_or(false)
    })
}

/// Open or close a specific Pane's verbosity menu. Opening a menu closes all
/// other Panes' verbosity menus so only one Details dropdown exists at a time.
pub fn set_verbosity_menu_open_for(leaf_id: &str, open: bool) {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        if open {
            for v in store.menu_open.values_mut() {
                *v = false;
            }
        }
        store.menu_open.insert(leaf_id.to_string(), open);
    });
}

pub fn toggle_verbosity_menu_for(leaf_id: &str) -> bool {
    let next = !is_verbosity_menu_open_for(leaf_id);
    set_verbosity_menu_open_for(leaf_id, next);
    next
}

/// Close all verbosity menus; returns the `leaf_id` that was open (if any).
pub fn close_all_verbosity_menus() -> Option<String> {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        let open_leaf = store
            .menu_open
            .iter()
            .find(|(_, v)| **v)
            .map(|(k, _)| k.clone());
        store.menu_open.clear();
        open_leaf
    })
}

pub fn open_verbosity_menu_leaf() -> Option<String> {
    PANE_LOCAL.with(|s| {
        s.borrow()
            .menu_open
            .iter()
            .find(|(_, v)| **v)
            .map(|(k, _)| k.clone())
    })
}

/// Store a pane's pill bottom-right anchor in window coordinates.
pub fn set_verb_anchor_for(leaf_id: &str, anchor: (f32, f32)) {
    PANE_LOCAL.with(|s| {
        s.borrow_mut().verb_anchors.insert(leaf_id.to_string(), anchor);
    });
}

pub fn verb_anchor_for(leaf_id: &str) -> Option<(f32, f32)> {
    PANE_LOCAL.with(|s| s.borrow().verb_anchors.get(leaf_id).copied())
}

/// Per-pane header `...` more-menu state (isolated by `leaf_id`).
#[allow(dead_code)]
pub fn is_header_more_menu_open_for(leaf_id: &str) -> bool {
    PANE_LOCAL.with(|s| {
        s.borrow()
            .header_more_open
            .get(leaf_id)
            .copied()
            .unwrap_or(false)
    })
}

#[allow(dead_code)]
pub fn toggle_header_more_menu_for(leaf_id: &str) -> bool {
    let next = !is_header_more_menu_open_for(leaf_id);
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        if next {
            for v in store.header_more_open.values_mut() {
                *v = false;
            }
        }
        store.header_more_open.insert(leaf_id.to_string(), next);
    });
    next
}

#[allow(dead_code)]
pub fn set_header_more_menu_open_for(leaf_id: &str, open: bool) {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        if open {
            for v in store.header_more_open.values_mut() {
                *v = false;
            }
        }
        store.header_more_open.insert(leaf_id.to_string(), open);
    });
}

/// Per-Pane scroll handle, follow-bottom, up-intent, last content signature and
/// jump-bottom request. All keyed by `leaf_id`.
pub fn scroll_handle_for(leaf_id: &str) -> ScrollHandle {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        let entry = store.scroll.entry(leaf_id.to_string()).or_insert_with(PaneScrollState::fresh);
        entry.handle.get_or_insert_with(ScrollHandle::new).clone()
    })
}

pub fn scroll_follow_bottom(leaf_id: &str) -> bool {
    PANE_LOCAL.with(|s| {
        s.borrow()
            .scroll
            .get(leaf_id)
            .map(|e| e.follow_bottom)
            .unwrap_or(true)
    })
}

pub fn set_scroll_follow_bottom(leaf_id: &str, follow: bool) {
    PANE_LOCAL.with(|s| {
        s.borrow_mut()
            .scroll
            .entry(leaf_id.to_string())
            .or_insert_with(PaneScrollState::fresh)
            .follow_bottom = follow;
    });
}

pub fn scroll_up_intent(leaf_id: &str) -> bool {
    PANE_LOCAL.with(|s| {
        s.borrow()
            .scroll
            .get(leaf_id)
            .map(|e| e.scroll_up_intent)
            .unwrap_or(false)
    })
}

pub fn set_scroll_up_intent(leaf_id: &str, up: bool) {
    PANE_LOCAL.with(|s| {
        s.borrow_mut()
            .scroll
            .entry(leaf_id.to_string())
            .or_insert_with(PaneScrollState::fresh)
            .scroll_up_intent = up;
    });
}

pub fn scroll_jump_requested(leaf_id: &str) -> bool {
    PANE_LOCAL.with(|s| {
        s.borrow_mut()
            .scroll
            .get_mut(leaf_id)
            .map(|e| std::mem::take(&mut e.jump_requested))
            .unwrap_or(false)
    })
}

pub fn set_scroll_jump_requested(leaf_id: &str, jump: bool) {
    PANE_LOCAL.with(|s| {
        s.borrow_mut()
            .scroll
            .entry(leaf_id.to_string())
            .or_insert_with(PaneScrollState::fresh)
            .jump_requested = jump;
    });
}

/// Records a content signature for the Pane and returns whether it changed since
/// the last render (false on first mount; caller checks first-mount separately).
pub fn record_scroll_signature(leaf_id: &str, sig: usize) -> (bool, bool) {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        let entry = store.scroll.entry(leaf_id.to_string()).or_insert_with(PaneScrollState::fresh);
        let changed = entry.last_sig.map(|prev| prev != sig).unwrap_or(false);
        let first_mount = entry.last_sig.is_none();
        entry.last_sig = Some(sig);
        (changed, first_mount)
    })
}

/// Clear per-pane ephemeral UI flags (useful when closing/resetting a leaf).
pub fn clear_pane_local_ui(leaf_id: &str) {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        store.menu_open.remove(leaf_id);
        store.header_more_open.remove(leaf_id);
        store.verb_anchors.remove(leaf_id);
        store.scroll.remove(leaf_id);
        store.verbosity_overrides.remove(leaf_id);
    });
    LAST_VIEWPORT_W.with(|m| {
        m.borrow_mut().remove(leaf_id);
    });
    DIVIDER_RESIZE_LAST_AT.with(|m| {
        m.borrow_mut().remove(leaf_id);
    });
}

/// Prune leaf entries that no longer exist in the active tree (prevents stale
/// overrides/menus from resurrecting if leaf ids are reused). Keeps only ids in
/// `live_leaf_ids`.
pub fn retain_live_leaves(live_leaf_ids: &HashSet<String>) {
    PANE_LOCAL.with(|s| {
        let mut store = s.borrow_mut();
        store.verbosity_overrides.retain(|k, _| live_leaf_ids.contains(k));
        store.menu_open.retain(|k, _| live_leaf_ids.contains(k));
        store.verb_anchors.retain(|k, _| live_leaf_ids.contains(k));
        store.header_more_open.retain(|k, _| live_leaf_ids.contains(k));
        store.scroll.retain(|k, _| live_leaf_ids.contains(k));
    });
    LAST_VIEWPORT_W.with(|m| {
        m.borrow_mut().retain(|k, _| live_leaf_ids.contains(k));
    });
    DIVIDER_RESIZE_LAST_AT.with(|m| {
        m.borrow_mut().retain(|k, _| live_leaf_ids.contains(k));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbosity_menu_is_scoped_to_target_leaf() {
        close_all_verbosity_menus();
        assert!(toggle_verbosity_menu_for("leaf-a"));
        assert!(is_verbosity_menu_open_for("leaf-a"));
        assert!(!is_verbosity_menu_open_for("leaf-b"));

        // Opening B closes A (single open menu at a time, per-leaf flags).
        assert!(toggle_verbosity_menu_for("leaf-b"));
        assert!(!is_verbosity_menu_open_for("leaf-a"));
        assert!(is_verbosity_menu_open_for("leaf-b"));

        // Toggling B off leaves both closed.
        assert!(!toggle_verbosity_menu_for("leaf-b"));
        assert!(open_verbosity_menu_leaf().is_none());
    }

    #[test]
    fn verbosity_override_is_per_leaf_and_global_sync_respects_overrides() {
        clear_verbosity_override("leaf-a");
        clear_verbosity_override("leaf-b");
        let g = Verbosity::Details;
        assert_eq!(effective_verbosity_for("leaf-a", g), Verbosity::Details);
        assert_eq!(effective_verbosity_for("leaf-b", g), Verbosity::Details);

        set_verbosity_for_leaf("leaf-a", Verbosity::All);
        assert_eq!(effective_verbosity_for("leaf-a", g), Verbosity::All);
        assert_eq!(effective_verbosity_for("leaf-b", g), Verbosity::Details);
        assert!(!pane_follows_global_verbosity("leaf-a"));
        assert!(pane_follows_global_verbosity("leaf-b"));

        // Ctrl+O global cycle changes global default; B follows, A keeps override.
        sync_global_verbosity(Verbosity::Overview);
        assert_eq!(effective_verbosity_for("leaf-a", Verbosity::Overview), Verbosity::All);
        assert_eq!(effective_verbosity_for("leaf-b", Verbosity::Overview), Verbosity::Overview);

        clear_verbosity_override("leaf-a");
        assert_eq!(effective_verbosity_for("leaf-a", Verbosity::Overview), Verbosity::Overview);
        set_verbosity_menu_open_for("leaf-a", true);
        set_verbosity_for_leaf("leaf-a", Verbosity::Details);
        assert!(!is_verbosity_menu_open_for("leaf-a"), "selecting verbosity closes menu");
    }

    #[test]
    fn card_keys_and_scroll_and_more_menus_are_isolated() {
        assert_ne!(pane_card_key("leaf-a", 3), pane_card_key("leaf-b", 3));
        assert_eq!(pane_card_key("leaf-a", 3), pane_card_key("leaf-a", 3));

        set_scroll_follow_bottom("leaf-a", false);
        set_scroll_up_intent("leaf-a", true);
        assert!(!scroll_follow_bottom("leaf-a"));
        assert!(scroll_up_intent("leaf-a"));
        assert!(scroll_follow_bottom("leaf-b"));
        assert!(!scroll_up_intent("leaf-b"));

        assert!(!is_header_more_menu_open_for("leaf-a"));
        assert!(toggle_header_more_menu_for("leaf-a"));
        assert!(is_header_more_menu_open_for("leaf-a"));
        assert!(!is_header_more_menu_open_for("leaf-b"));
        assert!(toggle_header_more_menu_for("leaf-b"));
        assert!(!is_header_more_menu_open_for("leaf-a"));
    }

    #[test]
    fn per_pane_anchors_do_not_collide() {
        set_verb_anchor_for("leaf-a", (100.0, 40.0));
        set_verb_anchor_for("leaf-b", (500.0, 40.0));
        assert_eq!(verb_anchor_for("leaf-a"), Some((100.0, 40.0)));
        assert_eq!(verb_anchor_for("leaf-b"), Some((500.0, 40.0)));
    }

    #[test]
    fn retain_live_leaves_and_clear_prune_orphaned_state() {
        set_verbosity_for_leaf("keep-leaf", Verbosity::All);
        set_verbosity_for_leaf("orphan-leaf", Verbosity::Overview);
        set_verb_anchor_for("orphan-leaf", (10.0, 20.0));
        mark_divider_resize_activity("orphan-leaf");
        record_viewport_width_change("orphan-leaf", 420.0);

        let mut live = HashSet::new();
        live.insert("keep-leaf".to_string());
        retain_live_leaves(&live);

        assert_eq!(verbosity_override_for("keep-leaf"), Some(Verbosity::All));
        assert_eq!(verbosity_override_for("orphan-leaf"), None);
        assert_eq!(verb_anchor_for("orphan-leaf"), None);
        assert!(!is_divider_resize_active("orphan-leaf"));

        clear_pane_local_ui("keep-leaf");
        assert_eq!(verbosity_override_for("keep-leaf"), None);
    }
}


thread_local! {
    static LAST_VIEWPORT_W: std::cell::RefCell<std::collections::HashMap<String, f32>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Track pane viewport width changes (divider drag / window resize).
/// Returns true when width changed compared to the previous frame.
pub fn record_viewport_width_change(leaf_id: &str, width_px: f32) -> bool {
    if width_px <= 1.0 { return false; }
    LAST_VIEWPORT_W.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 256 { map.clear(); }
        match map.get(leaf_id) {
            Some(prev) if (*prev - width_px).abs() > 0.5 => {
                map.insert(leaf_id.to_string(), width_px);
                true
            }
            None => {
                map.insert(leaf_id.to_string(), width_px);
                false
            }
            _ => false,
        }
    })
}


thread_local! {
    static DIVIDER_RESIZE_LAST_AT: std::cell::RefCell<std::collections::HashMap<String, std::time::Instant>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Mark that this leaf's pane width just changed (divider drag / resize). Scroll events arriving
/// within 300ms of a width change are layout reflow adjustments, not user scroll intent.
pub fn mark_divider_resize_activity(leaf_id: &str) {
    DIVIDER_RESIZE_LAST_AT.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() > 256 { map.clear(); }
        map.insert(leaf_id.to_string(), std::time::Instant::now());
    });
}

pub fn is_divider_resize_active(leaf_id: &str) -> bool {
    DIVIDER_RESIZE_LAST_AT.with(|m| {
        m.borrow().get(leaf_id).map(|t| t.elapsed().as_millis() < 300).unwrap_or(false)
    })
}
