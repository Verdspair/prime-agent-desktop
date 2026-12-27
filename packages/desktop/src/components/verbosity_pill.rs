//! Synchronized detail level (verbosity) selector pill for the top-right of conversation panes.
//! Shares the exact same `app.verbosity` state as the `Ctrl+O` shortcut.

use std::cell::{Cell, RefCell};
use gpui_kit::{
    anchored, AnchoredPositionMode, canvas, deferred, div, point, prelude::*, px,
    Anchor, AnyElement, Context, FocusHandle, KeyDownEvent, MouseButton, Pixels, SharedString,
};
use crate::theme::ThemePalette;
use crate::state::PrimeAgentApp;
use crate::icons::icon;
use super::verbosity::Verbosity;

const MENU_WIDTH: f32 = 150.0;

thread_local! {
    pub static VERBOSITY_MENU_OPEN: Cell<bool> = const { Cell::new(false) };
    // Window-coordinate bottom-right corner of the pill, captured each frame during prepaint.
    static VERB_PILL_ANCHOR: Cell<(f32, f32)> = const { Cell::new((0.0, 0.0)) };
    static VERB_MENU_FH: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
}

pub fn is_verbosity_menu_open() -> bool {
    VERBOSITY_MENU_OPEN.with(|o| o.get())
}

pub fn set_verbosity_menu_open(open: bool) {
    VERBOSITY_MENU_OPEN.with(|o| o.set(open));
}

fn verbosity_icon_name(v: Verbosity) -> &'static str {
    match v {
        Verbosity::Overview => "collapse-all",
        Verbosity::Details => "sliders",
        Verbosity::All => "eye",
    }
}

/// Compact pill button rendered in the conversation pane header (top-right).
/// Dropdown is mounted in a window-level `deferred` layer below the pill so it is
/// never clipped by parent `overflow_hidden` and never overlaps the hover tooltip.
pub fn verbosity_pill(
    p: &ThemePalette,
    current: Verbosity,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let open = is_verbosity_menu_open();
    let active_bg = p.c(&p.bg_active);
    let hover_bg = p.c(&p.bg_hover);
    let border_col = if open { p.c(&p.accent) } else { p.c(&p.border_subtle) };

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
        // Hide the tooltip while the dropdown is open so the tooltip never covers menu rows.
        .when(!open, |d| {
            d.tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Chat detail level (Ctrl+O to cycle)").build(w, cx))
        })
        .debug_selector(|| "verbosity-pill-btn".to_string())
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(cx.listener(|_this, _ev, w, cx| {
            let next = !VERBOSITY_MENU_OPEN.with(|o| o.get());
            VERBOSITY_MENU_OPEN.with(|o| o.set(next));
            if next {
                let fh = cx.focus_handle();
                fh.focus(w, cx);
                VERB_MENU_FH.with(|m| *m.borrow_mut() = Some(fh));
            } else {
                VERB_MENU_FH.with(|m| *m.borrow_mut() = None);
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

    let wrapper = div()
        .id("verbosity-pill-wrapper")
        .relative()
        .flex_shrink_0()
        .child(pill);

    if !open {
        let tracker = canvas(
            |bounds: gpui_kit::Bounds<Pixels>, _w, _cx| {
                VERB_PILL_ANCHOR.with(|a| a.set((
                    f32::from(bounds.origin.x) + f32::from(bounds.size.width),
                    f32::from(bounds.origin.y) + f32::from(bounds.size.height),
                )));
            },
            |_b, _p, _w, _cx| {},
        )
        .absolute()
        .left(px(0.)).top(px(0.))
        .w_full()
        .h_full();
        return wrapper.child(tracker).into_any_element();
    }

    let menu_fh: FocusHandle = VERB_MENU_FH.with(|m| {
        let mut b = m.borrow_mut();
        if b.is_none() { *b = Some(cx.focus_handle()); }
        b.clone().unwrap()
    });
    let (pill_right, pill_bottom) = VERB_PILL_ANCHOR.with(|a| a.get());
    // Right-align menu with pill right edge (clamped slightly inside left edge of window).
    let menu_x = (pill_right - MENU_WIDTH).max(6.0);
    let menu_y = pill_bottom + 4.0;

    let mut menu = div()
        .id("verbosity-dropdown-menu")
        .debug_selector(|| "verbosity-dropdown-menu-panel".to_string())
        .w(px(MENU_WIDTH))
        .rounded(px(6.))
        .bg(p.c(&p.bg_elevated))
        .border_1().border_color(p.c(&p.border_strong))
        .p_1()
        .flex().flex_col().gap(px(2.))
        .track_focus(&menu_fh)
        .on_action::<crate::EscapeGlobal>(cx.listener(|_this, _ev: &crate::EscapeGlobal, _w, cx| {
            VERBOSITY_MENU_OPEN.with(|o| o.set(false));
            VERB_MENU_FH.with(|m| *m.borrow_mut() = None);
            cx.stop_propagation();
            cx.notify();
        }))
        .capture_key_down(cx.listener(|_this, ev: &KeyDownEvent, _w, cx| {
            if ev.keystroke.key.as_str() == "escape" {
                VERBOSITY_MENU_OPEN.with(|o| o.set(false));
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
                    this.verbosity = v;
                    VERBOSITY_MENU_OPEN.with(|o| o.set(false));
                    VERB_MENU_FH.with(|m| *m.borrow_mut() = None);
                    cx.stop_propagation();
                    cx.notify();
                    cx.refresh_windows();
                }))
        );
    }

    // Window-level backdrop for click-outside dismissal (also occludes background hover so
    // no background tooltips flicker behind the menu).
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
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                    VERBOSITY_MENU_OPEN.with(|o| o.set(false));
                    VERB_MENU_FH.with(|m| *m.borrow_mut() = None);
                    cx.stop_propagation();
                    cx.refresh_windows();
                })
                .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
                    VERBOSITY_MENU_OPEN.with(|o| o.set(false));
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

    let tracker = canvas(
        |bounds: gpui_kit::Bounds<Pixels>, _w, _cx| {
            VERB_PILL_ANCHOR.with(|a| a.set((
                f32::from(bounds.origin.x) + f32::from(bounds.size.width),
                f32::from(bounds.origin.y) + f32::from(bounds.size.height),
            )));
        },
        |_b, _p, _w, _cx| {},
    )
    .absolute()
    .inset_0()
    .w_full()
    .h_full();

    wrapper
        .child(tracker)
        .child(deferred(overlay_root).with_priority(40))
        .into_any_element()
}
