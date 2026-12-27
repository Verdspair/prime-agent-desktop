//! Chat search bar (Ctrl+F inside conversation pane): real-time match count, next/prev navigation,
//! highlight matches and scroll to current match without leaving conversation flow.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;

use gpui_kit::{prelude::*, div, px, SharedString, Context, Entity, AnyElement, App, Window};
use gpui_kit::component::input::{Input, InputState, InputEvent, Enter, Escape};
use gpui_kit::component::Sizable;
use crate::theme::ThemePalette;
use crate::state::{PrimeAgentApp, PaneType};
use crate::state::TileNode;
use crate::icons::icon;

#[derive(Default, Clone)]
struct LeafSearchState {
    query: String,
    selected_match: usize,
    matches: Vec<usize>,
}

#[derive(Default)]
struct ChatSearchUi {
    open_for_leaf: Option<String>,
    input: Option<Entity<InputState>>,
    per_leaf: HashMap<String, LeafSearchState>,
}

thread_local! {
    static CS_UI: RefCell<ChatSearchUi> = RefCell::new(ChatSearchUi::default());
    static CS_HOTKEYS_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

fn collect_conversation_leaves(node: &TileNode, out: &mut Vec<String>) {
    match node {
        TileNode::Leaf { id, pane_type, .. } if matches!(pane_type, PaneType::Conversation) => out.push(id.clone()),
        TileNode::Leaf { .. } => {}
        TileNode::Split { first, second, .. } => {
            collect_conversation_leaves(first, out);
            collect_conversation_leaves(second, out);
        }
    }
}

/// Ensure Ctrl+F opens chat search even when a Textarea or Input is focused (keybindings otherwise
/// convert Ctrl+F into an Input-context action before root `on_key_down` can run).
pub fn ensure_chat_search_hotkeys(cx: &mut App) {
    let already = CS_HOTKEYS_INSTALLED.with(|f| f.replace(true));
    if already {
        return;
    }
    cx.intercept_keystrokes(move |ev, window, cx| {
        let ks = &ev.keystroke;
        // While chat search input is focused, handle Esc / Enter / Shift+Enter before Input's
        // own action handlers consume them (Input Escape otherwise clears text or swallows keydown).
        let is_search_open = CS_UI.with(|u| u.borrow().open_for_leaf.clone());
        if let Some(lid) = is_search_open {
            if !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
                let search_focused = CS_UI.with(|u| u.borrow().input.clone())
                    .map(|ent| {
                        let fh = gpui_kit::Focusable::focus_handle(ent.read(cx), cx);
                        fh.is_focused(window)
                    })
                    .unwrap_or(false);
                if search_focused {
                    if ks.key.as_str() == "escape" {
                        close_chat_search_in_window(window, cx);
                        window.refresh();
                        cx.stop_propagation();
                        return;
                    }
                    if ks.key.as_str() == "enter" || ks.key.as_str() == "return" {
                        step_match_for_leaf(&lid, if ks.modifiers.shift { -1 } else { 1 }, cx);
                        window.refresh();
                        cx.stop_propagation();
                        return;
                    }
                }
            }
        }
        // Sidebar search uses Ctrl+Shift+F so plain Ctrl+F is dedicated to chat search.
        if ks.modifiers.control && ks.modifiers.shift && !ks.modifiers.alt && ks.key.as_str() == "f" {
            if let Some(main_weak) = crate::MAIN_APP.with(|m| m.borrow().clone()) {
                if main_weak.update(cx, |app, app_cx| {
                    crate::components::sidebar::open_and_focus_search(app, window, app_cx);
                }).is_ok() {
                    window.refresh();
                    cx.stop_propagation();
                }
            }
            return;
        }
        if ks.modifiers.control && !ks.modifiers.shift && !ks.modifiers.alt && !ks.modifiers.platform && ks.key.as_str() == "f" {
            let Some(main_weak) = crate::MAIN_APP.with(|m| m.borrow().clone()) else { return; };
            let leaf_opt: Option<String> = main_weak
                .update(cx, |app, _| {
                    if app.settings_open {
                        return None;
                    }
                    if let Some(zid) = &app.zoomed_leaf {
                        return Some(zid.clone());
                    }
                    let mut conv_ids = Vec::new();
                    if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
                        collect_conversation_leaves(tree, &mut conv_ids);
                    }
                    // Prefer the conversation leaf bound to the currently focused agent.
                    let by_focus = conv_ids
                        .iter()
                        .find(|lid| app.bindings.get(*lid).copied() == Some(app.focus_agent_idx))
                        .cloned();
                    by_focus.or_else(|| conv_ids.first().cloned())
                })
                .ok()
                .flatten();
            if let Some(leaf) = leaf_opt {
                open_chat_search_in_window(&leaf, window, cx);
                window.refresh();
                cx.stop_propagation();
            }
        }
    })
    .detach();
}

pub fn open_chat_search_in_window(leaf_id: &str, window: &mut Window, cx: &mut App) {
    CS_UI.with(|u| u.borrow_mut().open_for_leaf = Some(leaf_id.to_string()));
    let ent = ensure_cs_input_in_app(window, cx);
    if let Some(ent) = ent {
        ent.update(cx, |s, cx_in| {
            s.focus(window, cx_in);
        });
    }
    window.refresh();
}

fn ensure_cs_input_in_app(window: &mut Window, cx: &mut App) -> Option<Entity<InputState>> {
    if let Some(e) = CS_UI.with(|u| u.borrow().input.clone()) {
        return Some(e);
    }
    let ent = cx.new(|cx| InputState::new(window, cx).placeholder("Search in conversation..."));
    cx.subscribe(&ent, |emitter, ev: &InputEvent, cx| {
        if matches!(ev, InputEvent::Change) {
            let q = emitter.read(cx).value().to_string();
            CS_UI.with(|u| {
                let mut b = u.borrow_mut();
                if let Some(lid) = b.open_for_leaf.clone() {
                    b.per_leaf.insert(lid, LeafSearchState {
                        query: q,
                        selected_match: 0,
                        matches: Vec::new(),
                    });
                }
            });
            cx.refresh_windows();
        }
    })
    .detach();
    CS_UI.with(|u| u.borrow_mut().input = Some(ent.clone()));
    Some(ent)
}

pub fn chat_search_is_open(leaf_id: &str) -> bool {
    CS_UI.with(|u| u.borrow().open_for_leaf.as_deref() == Some(leaf_id))
}

pub fn toggle_chat_search_for_leaf(leaf_id: &str, cx: &mut Context<PrimeAgentApp>) {
    if chat_search_is_open(leaf_id) {
        close_chat_search(cx);
    } else {
        open_chat_search(leaf_id, cx);
    }
}

pub fn open_chat_search(leaf_id: &str, cx: &mut Context<PrimeAgentApp>) {
    ensure_chat_search_hotkeys(cx);
    CS_UI.with(|u| u.borrow_mut().open_for_leaf = Some(leaf_id.to_string()));
    if let Some(ent) = ensure_cs_input(cx) {
        let weak = ent.downgrade();
        for h in cx.windows() {
            let _ = h.update(cx, |_v, window, app_cx| {
                if let Some(e) = weak.upgrade() {
                    e.update(app_cx, |s, cx_in| s.focus(window, cx_in));
                }
            });
        }
    }
    cx.notify();
}

pub fn close_chat_search_in_window(window: &mut Window, cx: &mut App) {
    CS_UI.with(|u| {
        let mut b = u.borrow_mut();
        if let Some(lid) = b.open_for_leaf.take() {
            if let Some(st) = b.per_leaf.get_mut(&lid) {
                st.selected_match = 0;
            }
        }
    });
    if let Some(ent) = CS_UI.with(|u| u.borrow().input.clone()) {
        ent.update(cx, |s, cx_in| {
            s.set_value("", window, cx_in);
        });
    }
    CS_UI.with(|u| {
        u.borrow_mut().per_leaf.clear();
    });
    window.refresh();
}

pub fn close_chat_search(cx: &mut Context<PrimeAgentApp>) {
    CS_UI.with(|u| {
        let mut b = u.borrow_mut();
        if let Some(lid) = b.open_for_leaf.take() {
            if let Some(st) = b.per_leaf.get_mut(&lid) {
                st.selected_match = 0;
            }
        }
    });
    if let Some(ent) = CS_UI.with(|u| u.borrow().input.clone()) {
        for h in cx.windows() {
            let e2 = ent.clone();
            if h.update(cx, |_v, window, app_cx| { e2.update(app_cx, |s, cx| s.set_value("", window, cx)); }).is_ok() { break; }
        }
    }
    CS_UI.with(|u| {
        u.borrow_mut().per_leaf.clear();
    });
    cx.notify();
}

pub fn active_search_query_for_leaf(leaf_id: &str) -> String {
    CS_UI.with(|u| {
        let b = u.borrow();
        if b.open_for_leaf.as_deref() == Some(leaf_id) {
            b.per_leaf.get(leaf_id).map(|s| s.query.clone()).unwrap_or_default()
        } else {
            String::new()
        }
    })
}

pub fn active_selected_match_for_leaf(leaf_id: &str) -> Option<usize> {
    CS_UI.with(|u| {
        let b = u.borrow();
        if b.open_for_leaf.as_deref() == Some(leaf_id) {
            b.per_leaf.get(leaf_id).and_then(|s| s.matches.get(s.selected_match).copied())
        } else {
            None
        }
    })
}

/// Selected match ordinal (0-based) and total matches for the search bar label and scroll sync.
pub fn selected_match_ordinal_for_leaf(leaf_id: &str) -> usize {
    CS_UI.with(|u| u.borrow().per_leaf.get(leaf_id).map(|s| s.selected_match).unwrap_or(0))
}

/// Find case-insensitive match ranges in original string byte coordinates (char-boundary safe).
pub fn find_text_match_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    if query.trim().is_empty() || text.is_empty() {
        return Vec::new();
    }
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut lower = String::new();
    let mut byte_map: Vec<(usize, usize)> = Vec::new();
    for (ci, ch) in text.char_indices() {
        let mut buf = [0u8; 4];
        let cs = ch.encode_utf8(&mut buf);
        let end_orig = ci + cs.len();
        for lc in ch.to_lowercase() {
            let mut lbuf = [0u8; 4];
            let ls = lc.encode_utf8(&mut lbuf);
            lower.push_str(ls);
            for _ in 0..ls.len() {
                byte_map.push((ci, end_orig));
            }
        }
    }
    let mut ranges = Vec::new();
    let mut from = 0usize;
    while from + needle.len() <= lower.len() {
        let Some(pos) = lower[from..].find(&needle) else { break; };
        let s = from + pos;
        let e = s + needle.len();
        if s < byte_map.len() && e - 1 < byte_map.len() {
            let orig_s = byte_map[s].0;
            let orig_e = byte_map[e - 1].1;
            if orig_e > orig_s {
                ranges.push(orig_s..orig_e);
            }
        }
        from = e.max(from + 1);
    }
    ranges
}

fn ensure_cs_input(cx: &mut Context<PrimeAgentApp>) -> Option<Entity<InputState>> {
    if let Some(e) = CS_UI.with(|u| u.borrow().input.clone()) { return Some(e); }
    let mut created = None;
    for h in cx.windows() {
        let res = h.update(cx, |_v, window, app_cx| app_cx.new(|cx| InputState::new(window, cx).placeholder("Search in conversation...")));
        if let Ok(ent) = res { created = Some(ent); break; }
    }
    if let Some(ref ent) = created {
        cx.subscribe(&ent, |_this, emitter, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                let q = emitter.read(cx).value().to_string();
                CS_UI.with(|u| {
                    let mut b = u.borrow_mut();
                    if let Some(lid) = b.open_for_leaf.clone() {
                        b.per_leaf.insert(lid, LeafSearchState {
                            query: q,
                            selected_match: 0,
                            matches: Vec::new(),
                        });
                    }
                });
                cx.notify();
            }
        }).detach();
        CS_UI.with(|u| u.borrow_mut().input = Some(ent.clone()));
    }
    created
}

fn focus_cs_input(cx: &mut Context<PrimeAgentApp>) {
    if let Some(ent) = ensure_cs_input(cx) {
        for h in cx.windows() {
            let e2 = ent.clone();
            if h.update(cx, |_v, window, app_cx| { e2.update(app_cx, |s, cx| s.focus(window, cx)); }).is_ok() { break; }
        }
    }
}

fn step_match_for_leaf(leaf_id: &str, delta: isize, cx: &mut App) {
    CS_UI.with(|u| {
        let mut b = u.borrow_mut();
        if let Some(st) = b.per_leaf.get_mut(leaf_id) {
            let n = st.matches.len();
            if n > 0 {
                if delta > 0 { st.selected_match = (st.selected_match + 1) % n; }
                else { st.selected_match = (st.selected_match + n - 1) % n; }
            }
        }
    });
    cx.refresh_windows();
}

fn block_search_text(b: &crate::mock::Block) -> String {
    match b {
        crate::mock::Block::UserText { text, .. } => text.clone(),
        crate::mock::Block::AssistantText { text } => text.clone(),
        crate::mock::Block::Thinking { text } => text.clone(),
        crate::mock::Block::CodeCell { code, stdout, result, stderr, .. } => format!("{}\n{}\n{}\n{}", code, stdout, result, stderr),
        crate::mock::Block::AgentMessage { body, peer_name, .. } => format!("{}\n{}", peer_name, body),
        crate::mock::Block::Spawn { child_name, task, .. } => format!("{}\n{}", child_name, task),
        crate::mock::Block::ImageCard { caption, path, .. } => format!("{}\n{}", caption, path),
        crate::mock::Block::DiffCard { file, lines, .. } => {
            let mut s = file.clone();
            for (_, l) in lines { s.push('\n'); s.push_str(l); }
            s
        }
    }
}

/// Compute all match block indices for the query on this leaf. Stored per-leaf so multiple
/// conversation panes never overwrite each other's navigation targets.
pub fn compute_matches_for_leaf(leaf_id: &str, blocks: &[crate::mock::Block]) -> Vec<usize> {
    let q = active_search_query_for_leaf(leaf_id).trim().to_lowercase();
    if q.is_empty() {
        CS_UI.with(|u| {
            let mut b = u.borrow_mut();
            let st = b.per_leaf.entry(leaf_id.to_string()).or_default();
            st.matches.clear();
        });
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        if block_search_text(b).to_lowercase().contains(&q) {
            matches.push(i);
        }
    }
    CS_UI.with(|u| {
        let mut b = u.borrow_mut();
        let st = b.per_leaf.entry(leaf_id.to_string()).or_default();
        st.matches = matches.clone();
        if st.selected_match >= matches.len() && !matches.is_empty() {
            st.selected_match = 0;
        }
    });
    matches
}

pub fn render_chat_search_bar(
    app: &PrimeAgentApp,
    leaf_id: &str,
    blocks: &[crate::mock::Block],
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let _ = app;
    if !chat_search_is_open(leaf_id) { return div().into_any_element(); }
    ensure_chat_search_hotkeys(cx);
    let Some(ent) = ensure_cs_input(cx) else { return div().into_any_element(); };
    let matches = compute_matches_for_leaf(leaf_id, blocks);
    let sel_idx = selected_match_ordinal_for_leaf(leaf_id);
    let count_label = if matches.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", sel_idx.min(matches.len().saturating_sub(1)) + 1, matches.len())
    };

    let lid_bar = leaf_id.to_string();
    let lid_key = leaf_id.to_string();
    let lid_prev = leaf_id.to_string();
    let lid_next = leaf_id.to_string();

    div()
        .id(SharedString::from(format!("chat-search-bar-{}", leaf_id)))
        .debug_selector(|| format!("chat-search-bar-{}", lid_bar))
        .w_full()
        .h(px(32.))
        .px_2p5()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .rounded(px(6.))
        .bg(p.c(&p.bg_card))
        .border_1().border_color(p.c(&p.accent))
        .capture_action::<Enter>(cx.listener(move |_this, ev: &Enter, _w, cx| {
            step_match_for_leaf(&lid_bar, if ev.shift { -1 } else { 1 }, cx);
            cx.stop_propagation();
        }))
        .capture_action::<Escape>(cx.listener(move |_this, _ev: &Escape, _w, cx| {
            close_chat_search(cx);
            cx.stop_propagation();
        }))
        .capture_key_down(cx.listener(move |_this, ev: &gpui_kit::KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            if ks.key.as_str() == "escape" {
                close_chat_search(cx);
                cx.stop_propagation();
            } else if ks.key.as_str() == "enter" || ks.key.as_str() == "return" {
                step_match_for_leaf(&lid_key, if ks.modifiers.shift { -1 } else { 1 }, cx);
                cx.stop_propagation();
            }
        }))
        .child(icon("search", 13., p.c(&p.accent)))
        .child(
            div().flex_1().min_w_0()
                .child(Input::new(&ent).appearance(false).bordered(false).small().w_full())
        )
        .child(div().text_size(px(10.5)).font_family("Maple Mono NF CN").text_color(p.c(&p.text_muted)).child(count_label))
        .child(
            div().id(SharedString::from(format!("cs-prev-{}", leaf_id))).cursor_pointer().px_1p5().py(px(2.)).rounded(px(4.))
                .hover(move |s| s.bg(p.c(&p.bg_hover)))
                .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Previous match (Shift+Enter)").build(w, cx))
                .on_click(cx.listener(move |_this, _, _, cx| { cx.stop_propagation(); step_match_for_leaf(&lid_prev, -1, cx); }))
                .child(icon("chevron-left", 11., p.c(&p.text_secondary)))
        )
        .child(
            div().id(SharedString::from(format!("cs-next-{}", leaf_id))).cursor_pointer().px_1p5().py(px(2.)).rounded(px(4.))
                .hover(move |s| s.bg(p.c(&p.bg_hover)))
                .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Next match (Enter)").build(w, cx))
                .on_click(cx.listener(move |_this, _, _, cx| { cx.stop_propagation(); step_match_for_leaf(&lid_next, 1, cx); }))
                .child(icon("chevron-right", 11., p.c(&p.text_secondary)))
        )
        .child(
            div().id(SharedString::from(format!("cs-close-{}", leaf_id))).cursor_pointer().px_1p5().py(px(2.)).rounded(px(4.))
                .hover(move |s| s.bg(p.c(&p.bg_hover)))
                .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Close search (Esc)").build(w, cx))
                .on_click(cx.listener(move |_this, _, _, cx| { close_chat_search(cx); cx.stop_propagation(); }))
                .child(icon("x", 12., p.c(&p.text_muted)))
        )
        .into_any_element()
}

#[cfg(all(test, feature = "test-support"))]
mod chat_search_hotkey_e2e_tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use crate::mock::Block;

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
            crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
            ensure_chat_search_hotkeys(cx);
        });
    }

    fn redraw(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..4 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn ctrl_f_opens_chat_search_focuses_input_and_navigates_and_closes(cx: &mut TestAppContext) {
        setup(cx);
        close_chat_search_for_test_reset();
        let (app_entity, cx) = cx.add_window_view(|window, cx| {
            crate::state::PrimeAgentApp::new(window, cx)
        });
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        app_entity.update(cx, |a, app_cx| {
            let mut s = crate::mock::AgentSessionData::new_pending("chat-search-root", "C:/test");
            s.blocks = vec![
                Block::UserText { text: "first alpha needle here".into(), time: "12:00".into() },
                Block::AssistantText { text: "second alpha needle match".into() },
            ];
            a.sessions = vec![s];
            a.focus_agent_idx = 0;
            a.preset_idx = 0;
            app_cx.notify();
        });
        redraw(cx);

        let tree = app_entity.read_with(cx, |a, _| a.bundle.trees[0].clone());
        let mut conv_ids = Vec::new();
        collect_conversation_leaves(&tree, &mut conv_ids);
        assert!(!conv_ids.is_empty());
        let expected_leaf = conv_ids[0].clone();
        assert!(!chat_search_is_open(&expected_leaf));

        // Press Ctrl+F to open search.
        cx.simulate_keystrokes("ctrl-f");
        cx.run_until_parked();
        redraw(cx);

        assert!(chat_search_is_open(&expected_leaf), "Ctrl+F must open chat search for active conversation leaf");
        let sel = format!("chat-search-bar-{}", expected_leaf);
        assert!(cx.debug_bounds(Box::leak(sel.clone().into_boxed_str())).is_some(), "search bar element rendered in pane");

        // Focus check: search input is focused.
        let search_focused = cx.update(|window, app_cx| {
            let ent = CS_UI.with(|u| u.borrow().input.clone()).expect("cs input created");
            let fh = gpui_kit::Focusable::focus_handle(ent.read(app_cx), app_cx);
            fh.is_focused(window)
        });
        assert!(search_focused, "chat search input must be focused after Ctrl+F");

        // Type query, check match count and navigation.
        cx.simulate_input("alpha needle");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(active_search_query_for_leaf(&expected_leaf), "alpha needle");
        assert_eq!(selected_match_ordinal_for_leaf(&expected_leaf), 0);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(selected_match_ordinal_for_leaf(&expected_leaf), 1, "Enter steps to next match");
        cx.simulate_keystrokes("shift-enter");
        cx.run_until_parked();
        assert_eq!(selected_match_ordinal_for_leaf(&expected_leaf), 0, "Shift+Enter steps back");

        // Esc closes chat search.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        redraw(cx);
        assert!(!chat_search_is_open(&expected_leaf), "Esc closes chat search");
        assert!(cx.debug_bounds(Box::leak(format!("chat-search-bar-{}", expected_leaf).into_boxed_str())).is_none());

        // Ctrl+Shift+F opens sidebar search instead of chat search.
        cx.simulate_keystrokes("ctrl-shift-f");
        cx.run_until_parked();
        redraw(cx);
        assert!(!chat_search_is_open(&expected_leaf), "Ctrl+Shift+F must NOT open chat search");
        assert!(crate::components::sidebar::sidebar_filter_open_for_test(), "Ctrl+Shift+F opens sidebar search");

        // Even with sidebar filter input focused, Ctrl+F in chat scope switches to chat search and focuses it.
        cx.simulate_keystrokes("ctrl-f");
        cx.run_until_parked();
        redraw(cx);
        assert!(chat_search_is_open(&expected_leaf), "Ctrl+F from sidebar input focus still opens chat search");
        let search_focused_after = cx.update(|window, app_cx| {
            let ent = CS_UI.with(|u| u.borrow().input.clone()).unwrap();
            gpui_kit::Focusable::focus_handle(ent.read(app_cx), app_cx).is_focused(window)
        });
        assert!(search_focused_after, "Ctrl+F steals focus to chat search input from sidebar input");
        close_chat_search_for_test_reset();
    }

    fn close_chat_search_for_test_reset() {
        CS_UI.with(|u| {
            u.borrow_mut().open_for_leaf = None;
            u.borrow_mut().per_leaf.clear();
        });
    }
}

pub fn active_chat_search_leaf() -> Option<String> {
    CS_UI.with(|u| u.borrow().open_for_leaf.clone())
}

pub fn close_active_chat_search(cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>) {
    if let Some(lid) = active_chat_search_leaf() {
        close_chat_search(cx);
    }
}
