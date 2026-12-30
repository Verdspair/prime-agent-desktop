//! Visual pane-link badge for tool panes (Inspect / Trace / Graph / Widgets) in a free-tiling layout.
//! Makes it unambiguous what an Inspect/Trace/Graph pane is linked to:
//!   - Follow Focus (global active agent)
//!   - Linked to a specific Conversation Pane's currently displayed Agent
//!   - Pinned to a specific Agent (independent of focus)
//! Clicking the badge opens a small menu to switch mode or pick the target pane/agent.

use std::cell::RefCell;
use std::collections::HashMap;
use gpui_kit::{prelude::*, div, px, SharedString, Context, AnyElement};
use crate::theme::ThemePalette;
use crate::state::{PrimeAgentApp, TileNode, PaneType};
use crate::icons::icon;

#[derive(Clone, Debug, PartialEq)]
pub enum ToolLinkMode {
    /// Follow global focused agent
    FollowFocus,
    /// Follow whatever agent is displayed inside a specific conversation leaf (by leaf_id)
    LinkedLeaf { leaf_id: String },
    /// Pin to a fixed session/agent index (or active session id)
    PinAgent(usize),
}

thread_local! {
    static LAST_BADGE_POS: RefCell<HashMap<String, (f32, f32)>> = RefCell::new(HashMap::new());
    static LINK_MODES: RefCell<HashMap<String, ToolLinkMode>> = RefCell::new(HashMap::new());
    static OPEN_MENU_FOR_LEAF: RefCell<Option<String>> = RefCell::new(None);
}

/// Close any open tool link badge menu.
pub fn close_open_menu() {
    OPEN_MENU_FOR_LEAF.with(|o| *o.borrow_mut() = None);
}

pub fn current_link_mode(leaf_id: &str) -> ToolLinkMode {
    LINK_MODES.with(|m| m.borrow().get(leaf_id).cloned()).unwrap_or(ToolLinkMode::FollowFocus)
}

pub fn set_link_mode(leaf_id: &str, mode: ToolLinkMode) {
    LINK_MODES.with(|m| { m.borrow_mut().insert(leaf_id.to_string(), mode); });
}

/// Resolve the effective agent_idx for a tool leaf given its link mode and the app state.
/// For LinkedLeaf: read `app.bound_agent(target_leaf_id, default)` so it always tracks what that conversation pane shows!
pub fn resolve_tool_agent(app: &PrimeAgentApp, tool_leaf_id: &str, _fallback_agent_idx: usize) -> usize {
    let n = app.sessions.len();
    if n == 0 { return 0; }
    match current_link_mode(tool_leaf_id) {
        ToolLinkMode::FollowFocus => app.focus_agent_idx.min(n - 1),
        ToolLinkMode::LinkedLeaf { leaf_id } => app.bound_agent(&leaf_id, app.focus_agent_idx).min(n - 1),
        ToolLinkMode::PinAgent(idx) => idx.min(n - 1),
    }
}

/// Return which conversation leaf_id this tool pane is currently linked to (for border highlight visualization).
#[allow(dead_code)]
pub fn linked_source_conversation_leaf(leaf_id: &str) -> Option<String> {
    match current_link_mode(leaf_id) {
        ToolLinkMode::LinkedLeaf { leaf_id } => Some(leaf_id),
        _ => None,
    }
}

fn collect_conversation_leaves(n: &TileNode, out: &mut Vec<(String, usize)>) {
    match n {
        TileNode::Leaf { id, pane_type, agent_idx } if matches!(pane_type, PaneType::Conversation) => {
            out.push((id.clone(), *agent_idx));
        }
        TileNode::Leaf { .. } => {}
        TileNode::Split { first, second, .. } => {
            collect_conversation_leaves(first, out);
            collect_conversation_leaves(second, out);
        }
    }
}

/// Render compact visual badge (`[link icon] <target label>` + chevron) for tool pane headers.
pub fn render_tool_link_badge(
    app: &PrimeAgentApp,
    tool_leaf_id: &str,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let mode = current_link_mode(tool_leaf_id);
    let is_open = OPEN_MENU_FOR_LEAF.with(|o| o.borrow().as_deref() == Some(tool_leaf_id));

    let (icon_name, label_text, fg_col, bg_col) = match &mode {
        ToolLinkMode::FollowFocus => {
            ("link-off", "Follow".to_string(), p.c(&p.text_secondary), p.c(&p.bg_card).alpha(0.))
        }
        ToolLinkMode::LinkedLeaf { .. } => {
            ("link", format!("Pane link"), p.c(&p.accent), p.c(&p.accent_soft))
        }
        ToolLinkMode::PinAgent(idx) => {
            let name = app.sessions.get(*idx).map(|s| s.name.clone()).unwrap_or_else(|| "Pinned".to_string());
            ("lock", name.chars().take(12).collect::<String>(), p.c(&p.sibling), p.c(&p.bg_card))
        }
    };
    // Show concrete agent name in label for LinkedLeaf too so user sees which session it shows
    let label_final = match &mode {
        ToolLinkMode::LinkedLeaf { leaf_id } => {
            let idx = app.bound_agent(leaf_id, app.focus_agent_idx);
            let nm = app.sessions.get(idx).map(|s| s.name.clone()).unwrap_or_else(|| "Pane".into());
            format!("{}", nm.chars().take(14).collect::<String>())
        }
        _ => label_text,
    };

    let hover_bg = p.c(&p.bg_hover);
    let leaf_c = tool_leaf_id.to_string();
    let menu_pos = LAST_BADGE_POS.with(|m| {
        m.borrow()
            .get(tool_leaf_id)
            .copied()
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .map(|(x, y)| (x.max(4.0), (y + 24.0).max(4.0)))
            .unwrap_or((40.0, 80.0))
    });
    let badge = div()
        .id(SharedString::from(format!("link-badge-{}", tool_leaf_id)))
        .cursor_pointer()
        .h(px(22.))
        .min_w(px(36.))
        .max_w(px(92.))
        .px_1p5()
        .rounded(px(4.))
        .bg(if is_open { p.c(&p.bg_active) } else { bg_col })
        .border_1().border_color(if is_open || !matches!(mode, ToolLinkMode::FollowFocus) { p.c(&p.accent).alpha(0.45) } else { p.c(&p.border_subtle).alpha(0.4) })
        .hover(move |s| s.bg(hover_bg))
        .flex().flex_row().items_center().gap_1()
        .flex_shrink(1.0)
        .overflow_hidden()
        .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Link target for this tool pane (choose which conversation/agent it follows)").build(w, cx))
        .on_mouse_down(gpui_kit::MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            crate::components::pane_frame::close_tab_menu();
            OPEN_MENU_FOR_LEAF.with(|o| {
                let mut b = o.borrow_mut();
                *b = if b.as_deref() == Some(&leaf_c) { None } else { Some(leaf_c.clone()) };
            });
            cx.stop_propagation();
            cx.notify();
        }))
        .child(icon(icon_name, 11., fg_col))
        .child(
            div().text_size(px(10.)).font_family("Maple Mono NF CN").text_color(fg_col)
                .flex_shrink(1.0)
                .whitespace_nowrap().truncate().min_w_0()
                .child(label_final)
        )
        .child(icon("chevron-down", 9., p.c(&p.text_muted)));

    let anchor_leaf = tool_leaf_id.to_string();
    let badge_wrap = div()
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .min_w(px(36.))
        .max_w(px(92.))
        .flex_shrink(1.0)
        .child(
            div().absolute().left(px(0.)).top(px(0.)).w(px(1.)).h(px(1.))
                .child(gpui_kit::canvas(
                    |b: gpui_kit::Bounds<gpui_kit::Pixels>, _w, _cx| (f32::from(b.origin.x), f32::from(b.origin.y)),
                    move |_, (bx, by), _w, _cx| {
                        if bx.is_finite() && by.is_finite() {
                            LAST_BADGE_POS.with(|m| { m.borrow_mut().insert(anchor_leaf, (bx, by)); });
                        }
                    },
                ).w_full().h_full())
        )
        .child(badge);

    if !is_open { return badge_wrap.into_any_element(); }

    // Menu: Follow focus | Link to specific conversation pane | Pin to specific agent
    let mut menu = div()
        .id(SharedString::from(format!("link-menu-{}", tool_leaf_id)))
        .w(px(236.))
        .rounded(px(6.))
        .bg(p.c(&p.bg_elevated))
        .border_1().border_color(p.c(&p.border_strong))
        .p_1()
        .flex().flex_col().gap(px(1.))
        .on_mouse_down(gpui_kit::MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(|_, _w, cx| cx.stop_propagation());

    let item = |id_str: String, ic: &str, txt: String, active: bool, m_mode: ToolLinkMode, cx: &mut Context<PrimeAgentApp>| {
        let lid = tool_leaf_id.to_string();
        let row_h = p.c(&p.bg_hover);
        let sel_bg = p.c(&p.bg_active);
        div()
            .id(SharedString::from(id_str))
            .cursor_pointer()
            .w_full().h(px(26.)).px_2().rounded(px(4.))
            .bg(if active { sel_bg } else { p.c(&p.bg_elevated) })
            .hover(move |s| s.bg(row_h))
            .flex().flex_row().items_center().justify_between()
            .child(
                div().flex().flex_row().items_center().gap_2().min_w_0()
                    .child(icon(ic, 11., if active { p.c(&p.accent) } else { p.c(&p.text_secondary) }))
                    .child(div().text_size(px(10.5)).truncate().min_w_0().text_color(if active { p.c(&p.text_primary) } else { p.c(&p.text_secondary) }).child(txt))
            )
            .when(active, |d| d.child(icon("check", 10., p.c(&p.accent))))
            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                set_link_mode(&lid, m_mode.clone());
                OPEN_MENU_FOR_LEAF.with(|o| *o.borrow_mut() = None);
                cx.stop_propagation();
                cx.notify();
            }))
    };

    menu = menu.child(item(
        format!("lm-focus-{}", tool_leaf_id), "link-off", "Follow focused agent".into(),
        mode == ToolLinkMode::FollowFocus, ToolLinkMode::FollowFocus, cx,
    ));

    // Linked to a specific conversation pane
    let mut convs = Vec::new();
    if let Some(tree) = app.bundle.trees.get(app.preset_idx) {
        collect_conversation_leaves(tree, &mut convs);
    }
    if !convs.is_empty() {
        menu = menu.child(
            div().px_2().pt_1p5().pb_0p5().text_size(px(9.5)).text_color(p.c(&p.text_faint)).child("Link to conversation pane")
        );
        for (idx, (leaf_id, default_agent)) in convs.iter().enumerate() {
            let agent_i = app.bound_agent(leaf_id, *default_agent);
            let sname = app.sessions.get(agent_i).map(|s| s.name.clone()).unwrap_or_else(|| format!("Agent {}", idx + 1));
            let short_l = format!("{} ({})", leaf_id.chars().take(8).collect::<String>(), sname.chars().take(10).collect::<String>());
            let active = matches!(&mode, ToolLinkMode::LinkedLeaf { leaf_id: l } if l == leaf_id);
            menu = menu.child(item(
                format!("lm-leaf-{}-{}", tool_leaf_id, idx), "link", short_l, active,
                ToolLinkMode::LinkedLeaf { leaf_id: leaf_id.clone() }, cx,
            ));
        }
    }

    // Pin to specific agent
    menu = menu.child(
        div().px_2().pt_1p5().pb_0p5().text_size(px(9.5)).text_color(p.c(&p.text_faint)).child("Pin to agent")
    );
    for (ai, s) in app.sessions.iter().take(12).enumerate() {
        let active = mode == ToolLinkMode::PinAgent(ai);
        menu = menu.child(item(
            format!("lm-pin-{}-{}", tool_leaf_id, ai), "lock",
            s.name.chars().take(20).collect::<String>(), active,
            ToolLinkMode::PinAgent(ai), cx,
        ));
    }

    let overlay = div()
        .w(px(0.)).h(px(0.))
        .child(
            div().absolute().left(px(menu_pos.0)).top(px(menu_pos.1)).child(menu)
        );
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w(px(36.))
        .max_w(px(92.))
        .flex_shrink(1.0)
        .child(badge_wrap)
        .child(gpui_kit::deferred(overlay).with_priority(35))
        .into_any_element()
}
