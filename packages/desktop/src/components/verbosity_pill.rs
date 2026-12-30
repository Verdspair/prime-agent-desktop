//! Per-pane detail level (verbosity) selector pill for conversation pane headers.

//! Menu open state, anchor coordinates and display level override are isolated

//! per `leaf_id`; explicit selection writes a per-pane override in

//! `pane_local_state` without touching other Panes' display.



use std::cell::{Cell, RefCell};

use std::collections::HashMap;

use gpui_kit::{

    anchored, AnchoredPositionMode, canvas, deferred, div, point, prelude::*, px,

    Anchor, AnyElement, Context, FocusHandle, KeyDownEvent, MouseButton, Pixels, SharedString,

};

use crate::theme::ThemePalette;

use crate::state::PrimeAgentApp;

use crate::icons::icon;

use super::verbosity::Verbosity;

use super::pane_local_state;



const MENU_WIDTH: f32 = 150.0;



thread_local! {

    /// Legacy global open flag kept for tests / callers using zero-arg

    /// `is_verbosity_menu_open()` / `set_verbosity_menu_open()`. Per-pane menu

    /// state lives in `pane_local_state` keyed by `leaf_id`.

    pub static VERBOSITY_MENU_OPEN: Cell<bool> = const { Cell::new(false) };

    static VERB_MENU_FH: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };

    static VERB_LEAF_FH: RefCell<HashMap<String, FocusHandle>> = RefCell::new(HashMap::new());

    static LEGACY_VERB_ANCHOR: Cell<Option<(f32, f32)>> = const { Cell::new(None) };

}



pub fn is_verbosity_menu_open() -> bool {

    pane_local_state::open_verbosity_menu_leaf().is_some()

        || VERBOSITY_MENU_OPEN.with(|o| o.get())

}



pub fn is_verbosity_menu_open_for(leaf_id: &str) -> bool {

    VERBOSITY_MENU_OPEN.with(|o| o.get()) || pane_local_state::is_verbosity_menu_open_for(leaf_id)

}



/// Legacy zero-arg setter (closes all pane menus when `open == false`, or marks

/// the legacy standalone pill menu open when `open == true`).

pub fn set_verbosity_menu_open(open: bool) {

    VERBOSITY_MENU_OPEN.with(|o| o.set(open));

    if !open {

        pane_local_state::close_all_verbosity_menus();

    }

}



pub fn set_verbosity_menu_open_for(leaf_id: &str, open: bool) {

    VERBOSITY_MENU_OPEN.with(|o| o.set(false));

    pane_local_state::set_verbosity_menu_open_for(leaf_id, open);

}



fn focus_handle_for_leaf(leaf_id: &str, cx: &mut Context<PrimeAgentApp>) -> FocusHandle {

    VERB_LEAF_FH.with(|m| {

        let mut map = m.borrow_mut();

        map.entry(leaf_id.to_string())

            .or_insert_with(|| cx.focus_handle())

            .clone()

    })

}



fn verbosity_icon_name(v: Verbosity) -> &'static str {

    match v {

        Verbosity::Overview => "collapse-all",

        Verbosity::Details => "sliders",

        Verbosity::All => "eye",

    }

}



fn render_pill_inner(

    p: &ThemePalette,

    current: Verbosity,

    leaf_key: Option<String>,

    cx: &mut Context<PrimeAgentApp>,

) -> AnyElement {

    let leaf_id = leaf_key.clone().unwrap_or_default();

    let open = match &leaf_key {

        Some(lid) => is_verbosity_menu_open_for(lid),

        None => VERBOSITY_MENU_OPEN.with(|o| o.get()),

    };

    let active_bg = p.c(&p.bg_active);

    let hover_bg = p.c(&p.bg_hover);

    let border_col = if open { p.c(&p.accent) } else { p.c(&p.border_subtle) };

    let pill_leaf = leaf_key.clone();



    let pill = div()

        .id("pane-verbosity-pill")

        .cursor_pointer()

        .h(px(22.))

        .px_1p5()

        .rounded(px(4.))

        .bg(if open { active_bg } else { p.c(&p.bg_card).alpha(0.) })

        .border_1().border_color(if open { border_col } else { p.c(&p.border_subtle).alpha(0.5) })

        .hover(move |s| s.bg(hover_bg))

        .flex().flex_row().items_center().gap_1()

        .flex_shrink_0()

        .when(!open, |d| {

            d.tooltip(|w, cx| {
                gpui_kit::component::tooltip::Tooltip::new(format!(
                    "Chat detail level ({} to cycle)",
                    crate::platform::fmt_shortcut("Ctrl+O")
                ))
                .build(w, cx)
            })

        })

        .debug_selector(|| "verbosity-pill-btn".to_string())

        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())

        .on_click(cx.listener(move |_this, _ev, w, cx| {

            match &pill_leaf {

                Some(lid) => {

                    let next = pane_local_state::toggle_verbosity_menu_for(lid);

                    VERBOSITY_MENU_OPEN.with(|o| o.set(false));

                    if next {

                        let fh = focus_handle_for_leaf(lid, cx);

                        fh.focus(w, cx);

                        VERB_MENU_FH.with(|m| *m.borrow_mut() = Some(fh));

                    } else {

                        VERB_MENU_FH.with(|m| *m.borrow_mut() = None);

                    }

                }

                None => {

                    let next = !VERBOSITY_MENU_OPEN.with(|o| o.get());

                    VERBOSITY_MENU_OPEN.with(|o| o.set(next));

                    if next {

                        let fh = cx.focus_handle();

                        fh.focus(w, cx);

                        VERB_MENU_FH.with(|m| *m.borrow_mut() = Some(fh));

                    } else {

                        VERB_MENU_FH.with(|m| *m.borrow_mut() = None);

                    }

                }

            }

            cx.stop_propagation();

            cx.notify();

        }))

        .child(icon(verbosity_icon_name(current), 11.5, p.c(&p.accent)))

        .child(

            div().text_size(px(10.))

                .font_family("Maple Mono NF CN")

                .text_color(p.c(&p.text_primary))

                .whitespace_nowrap()

                .flex_shrink_0()

                .child(current.label())

        )

        .child(icon("chevron-down", 10., p.c(&p.text_muted)));



    let wrapper_id = match &leaf_key {

        Some(lid) => SharedString::from(format!("verbosity-pill-wrapper-{}", lid)),

        None => SharedString::from("verbosity-pill-wrapper"),

    };

    let wrapper = div()

        .id(wrapper_id)

        .relative()

        .flex_shrink_0()

        .child(pill);



    let anchor_leaf = leaf_id.clone();

    let tracker_open = open;

    let tracker = canvas(

        move |bounds: gpui_kit::Bounds<Pixels>, window, _cx| {

            let rx = f32::from(bounds.origin.x) + f32::from(bounds.size.width);

            let by = f32::from(bounds.origin.y) + f32::from(bounds.size.height);

            if rx.is_finite() && by.is_finite() && rx > 1.0 && by > 1.0 {

                let prev = if !anchor_leaf.is_empty() {

                    pane_local_state::verb_anchor_for(&anchor_leaf)

                } else {

                    LEGACY_VERB_ANCHOR.with(|c| c.get())

                };

                let changed = prev

                    .map(|(px0, py0)| (px0 - rx).abs() > 0.5 || (py0 - by).abs() > 0.5)

                    .unwrap_or(true);

                if !anchor_leaf.is_empty() {

                    pane_local_state::set_verb_anchor_for(&anchor_leaf, (rx, by));

                } else {

                    LEGACY_VERB_ANCHOR.with(|c| c.set(Some((rx, by))));

                }

                if tracker_open && changed {

                    window.on_next_frame(|w, _cx| w.refresh());

                }

            }

        },

        |_b, _p, _w, _cx| {},

    )

    .absolute()

    .left(px(0.)).top(px(0.))

    .w_full()

    .h_full();

    if !open {

        return wrapper.child(tracker).into_any_element();

    }



    let menu_fh: FocusHandle = match &leaf_key {

        Some(lid) => VERB_MENU_FH.with(|m| {

            let mut b = m.borrow_mut();

            if b.is_none() {

                b.replace(focus_handle_for_leaf(lid, cx));

            }

            b.clone().unwrap()

        }),

        None => VERB_MENU_FH.with(|m| {

            let mut b = m.borrow_mut();

            if b.is_none() { *b = Some(cx.focus_handle()); }

            b.clone().unwrap()

        }),

    };



    let anchor_pos = if !leaf_id.is_empty() {

        pane_local_state::verb_anchor_for(&leaf_id)

    } else {

        LEGACY_VERB_ANCHOR.with(|c| c.get())

    }

    .filter(|&(rx, by)| rx.is_finite() && by.is_finite() && rx > 1.0 && by > 1.0);

    let Some((pill_right, pill_bottom)) = anchor_pos else {

        // Defer rendering the floating menu until `tracker` measures valid pill bounds

        // so it never flashes at top-left (6, 4) on first open.

        return wrapper.child(tracker).into_any_element();

    };

    let menu_x = (pill_right - MENU_WIDTH).max(6.0);

    let menu_y = pill_bottom + 4.0;

    let menu_leaf_for_esc1 = leaf_key.clone();

    let menu_leaf_for_esc2 = leaf_key.clone();



    let mut menu = div()

        .id("verbosity-dropdown-menu")

        .debug_selector(|| "verbosity-dropdown-menu-panel".to_string())

        .w(px(MENU_WIDTH))

        .rounded(px(6.))

        .bg(p.c(&p.bg_elevated))

        .border_1().border_color(p.c(&p.border_strong))

        .shadow_lg()

        .p_1()

        .flex().flex_col().gap(px(2.))

        .track_focus(&menu_fh)

        .on_action::<crate::EscapeGlobal>(cx.listener(move |_this, _ev: &crate::EscapeGlobal, _w, cx| {

            match &menu_leaf_for_esc1 {

                Some(lid) => set_verbosity_menu_open_for(lid, false),

                None => set_verbosity_menu_open(false),

            }

            VERB_MENU_FH.with(|m| *m.borrow_mut() = None);

            cx.stop_propagation();

            cx.notify();

        }))

        .capture_key_down(cx.listener(move |_this, ev: &KeyDownEvent, _w, cx| {

            if ev.keystroke.key.as_str() == "escape" {

                match &menu_leaf_for_esc2 {

                    Some(lid) => set_verbosity_menu_open_for(lid, false),

                    None => set_verbosity_menu_open(false),

                }

                VERB_MENU_FH.with(|m| *m.borrow_mut() = None);

                cx.stop_propagation();

                cx.notify();

            }

        }))

        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation());



    for v in Verbosity::ALL {

        let selected = v == current;

        let row_bg = p.c(&p.bg_hover);

        let sel_bg = p.c(&p.bg_active);

        let accent_c = p.c(&p.accent);

        let sec_c = p.c(&p.text_secondary);

        let pri_c = p.c(&p.text_primary);

        let opt_leaf = leaf_key.clone();

        menu = menu.child(

            div()

                .id(SharedString::from(format!("verbosity-opt-{}", v.label())))

                .debug_selector(|| format!("verbosity-opt-bounds-{}", v.label()))

                .cursor_pointer()

                .w_full()

                .h(px(26.))

                .px_2()

                .rounded(px(4.))

                .bg(if selected { sel_bg } else { p.c(&p.bg_elevated) })

                .hover(move |s| s.bg(row_bg))

                .flex().flex_row().items_center().justify_between().gap_2()

                .child(

                    div().flex().flex_row().items_center().gap_2().min_w_0()

                        .child(icon(verbosity_icon_name(v), 12., if selected { accent_c } else { sec_c }))

                        .child(

                            div().text_size(px(11.)).font_family("Maple Mono NF CN")

                                .text_color(if selected { pri_c } else { sec_c })

                                .whitespace_nowrap()

                                .flex_shrink_0()

                                .child(v.label())

                        )

                )

                .when(selected, |d| d.child(icon("check", 11., accent_c)))

                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, _w, cx| {

                    match &opt_leaf {

                        Some(lid) => {

                            // Per-pane override: other Panes and app.verbosity are untouched.

                            pane_local_state::set_verbosity_for_leaf(lid, v);

                        }

                        None => {

                            this.verbosity = v;

                        }

                    }

                    set_verbosity_menu_open(false);

                    VERB_MENU_FH.with(|m| *m.borrow_mut() = None);

                    cx.stop_propagation();

                    cx.notify();

                    cx.refresh_windows();

                }))

        );

    }



    let backdrop_leaf1 = leaf_key.clone();

    let backdrop_leaf2 = leaf_key.clone();

    let backdrop = anchored()

        .position_mode(AnchoredPositionMode::Window)

        .anchor(Anchor::TopLeft)

        .position(point(px(0.), px(0.)))

        .child(

            div()

                .id("verbosity-menu-backdrop")

                .occlude()

                .w(px(20000.))

                .h(px(20000.))

                .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {

                    match &backdrop_leaf1 {

                        Some(lid) => set_verbosity_menu_open_for(lid, false),

                        None => set_verbosity_menu_open(false),

                    }

                    VERB_MENU_FH.with(|m| *m.borrow_mut() = None);

                    cx.stop_propagation();

                    cx.refresh_windows();

                })

                .on_mouse_down(MouseButton::Right, move |_ev, _w, cx| {

                    match &backdrop_leaf2 {

                        Some(lid) => set_verbosity_menu_open_for(lid, false),

                        None => set_verbosity_menu_open(false),

                    }

                    VERB_MENU_FH.with(|m| *m.borrow_mut() = None);

                    cx.stop_propagation();

                    cx.refresh_windows();

                })

                .on_scroll(|_ev, _w, cx| cx.stop_propagation()),

        );



    let panel_anchored = anchored()

        .position_mode(AnchoredPositionMode::Window)

        .anchor(Anchor::TopLeft)

        .position(point(px(menu_x), px(menu_y)))

        .snap_to_window_with_margin(px(6.))

        .child(menu);



    let overlay_root = div()

        .w(px(0.))

        .h(px(0.))

        .child(backdrop)

        .child(panel_anchored);



    wrapper

        .child(tracker)

        .child(deferred(overlay_root).with_priority(40))

        .into_any_element()

}



/// Legacy standalone pill bound to global `app.verbosity` (used by legacy probes).

#[allow(dead_code)]
pub fn verbosity_pill(

    p: &ThemePalette,

    current: Verbosity,

    cx: &mut Context<PrimeAgentApp>,

) -> AnyElement {

    render_pill_inner(p, current, None, cx)

}



/// Pane-local verbosity pill: menu open state, anchor and selected level are

/// scoped to `leaf_id` via `pane_local_state`.

pub fn verbosity_pill_for(

    leaf_id: &str,

    p: &ThemePalette,

    global_verbosity: Verbosity,

    cx: &mut Context<PrimeAgentApp>,

) -> AnyElement {

    let current = pane_local_state::effective_verbosity_for(leaf_id, global_verbosity);

    render_pill_inner(p, current, Some(leaf_id.to_string()), cx)

}

