//! Session rename modal (triggered by double-clicking a session in Sidebar).
//! Standalone modal rendered at root overlay layer; queues confirmed rename action for state layer.

use std::cell::RefCell;
use gpui_kit::{prelude::*, div, px, FontWeight, Context, Entity, AnyElement};
use gpui_kit::component::input::{Input, InputState, InputEvent};
use gpui_kit::component::Sizable;
use crate::state::PrimeAgentApp;
use crate::icons::icon;

#[derive(Clone, Debug)]
pub enum RenameModalAction {
    Confirm { agent_idx: usize, new_name: String },
}

thread_local! {
    static RENAME_TARGET: RefCell<Option<(usize, String)>> = const { RefCell::new(None) };
    static RENAME_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static RENAME_ACTIONS: RefCell<Vec<RenameModalAction>> = const { RefCell::new(Vec::new()) };
}

#[allow(dead_code)]
pub fn open_rename_modal(agent_idx: usize, current_name: &str) {
    RENAME_TARGET.with(|t| *t.borrow_mut() = Some((agent_idx, current_name.to_string())));
    RENAME_MODAL_INITIALIZED.with(|f| f.set(false));
}

pub fn close_rename_modal(cx: &mut Context<PrimeAgentApp>) {
    RENAME_TARGET.with(|t| *t.borrow_mut() = None);
    RENAME_MODAL_INITIALIZED.with(|f| f.set(false));
    cx.notify();
}

pub fn rename_modal_is_open() -> bool {
    RENAME_TARGET.with(|t| t.borrow().is_some())
}

pub fn take_rename_actions() -> Vec<RenameModalAction> {
    RENAME_ACTIONS.with(|a| std::mem::take(&mut *a.borrow_mut()))
}

fn ensure_input(cx: &mut Context<PrimeAgentApp>) -> Option<Entity<InputState>> {
    if let Some(e) = RENAME_INPUT.with(|i| i.borrow().clone()) { return Some(e); }
    let mut created = None;
    for h in cx.windows() {
        if let Ok(ent) = h.update(cx, |_v, window, app_cx| app_cx.new(|cx| InputState::new(window, cx).placeholder("Session name..."))) {
            created = Some(ent); break;
        }
    }
    if let Some(ref ent) = created {
        cx.subscribe(ent, |_this, emitter, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::PressEnter { .. }) {
                let val = emitter.read(cx).value().to_string().trim().to_string();
                if !val.is_empty() {
                    if let Some((idx, _)) = RENAME_TARGET.with(|t| t.borrow().clone()) {
                        RENAME_ACTIONS.with(|a| a.borrow_mut().push(RenameModalAction::Confirm { agent_idx: idx, new_name: val }));
                        RENAME_TARGET.with(|t| *t.borrow_mut() = None);
                        RENAME_MODAL_INITIALIZED.with(|f| f.set(false));
                        crate::MAIN_APP.with(|m| {
                            if let Some(ref w) = *m.borrow() {
                                let _ = w.update(cx, |_a, c| c.notify());
                            }
                        });
                    }
                }
            }
        }).detach();
        RENAME_INPUT.with(|i| *i.borrow_mut() = Some(ent.clone()));
    }
    created
}

fn submit_rename_from_ui(_this: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    if let Some((idx, _)) = RENAME_TARGET.with(|t| t.borrow().clone()) {
        let val = RENAME_INPUT.with(|i| i.borrow().clone())
            .map(|e| e.read(cx).value().to_string().trim().to_string())
            .unwrap_or_default();
        if !val.is_empty() {
            RENAME_ACTIONS.with(|a| a.borrow_mut().push(RenameModalAction::Confirm { agent_idx: idx, new_name: val }));
            RENAME_TARGET.with(|t| *t.borrow_mut() = None);
            RENAME_MODAL_INITIALIZED.with(|f| f.set(false));
            cx.notify();
        }
    }
}

pub fn render_rename_modal(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> Option<AnyElement> {
    let (_idx, cur_name) = RENAME_TARGET.with(|t| t.borrow().clone())?;
    let p = app.theme().clone();
    let Some(ent) = ensure_input(cx) else { return None; };

    // Populate initial value and focus once when modal first opens
    let needs_init = RENAME_MODAL_INITIALIZED.with(|f| {
        let was = f.replace(true);
        !was
    });
    if needs_init {
        let t2 = ent.clone();
        let initial = cur_name.clone();
        for h in cx.windows() {
            let e2 = t2.clone(); let init = initial.clone();
            let _ = h.update(cx, |_v, window, app_cx| {
                window.defer(app_cx, move |window, app| {
                    e2.update(app, |s, c| { s.set_value(init, window, c); s.focus(window, c); s.select_all(window, c); });
                });
            });
        }
    }

    Some(
        div()
            .id("rename-modal-root")
            .absolute().left(px(0.)).top(px(0.)).size_full()
            .capture_action(cx.listener(|_this, _: &gpui_kit::component::input::Escape, _w, cx| {
                close_rename_modal(cx);
                cx.stop_propagation();
            }))
            .capture_key_down(cx.listener(|_this, ev: &gpui_kit::KeyDownEvent, _w, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    close_rename_modal(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .id("rename-modal-backdrop")
                    .absolute().left(px(0.)).top(px(0.)).size_full()
                    .bg(gpui_kit::hsla(0., 0., 0.04, 0.62))
                    .flex().items_center().justify_center()
                    .on_click(cx.listener(|_this, _, _, cx| close_rename_modal(cx)))
                    .child(
                        div()
                            .id("rename-modal-card")
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .w(px(360.)).rounded(px(8.))
                            .bg(p.c(&p.bg_elevated))
                            .border_1().border_color(p.c(&p.border_strong))
                            .p_4()
                            .flex().flex_col().gap_3()
                            .child(
                                div().flex().flex_row().items_center().justify_between()
                                    .child(
                                        div().flex().flex_row().items_center().gap_2()
                                            .child(icon("pencil", 13., p.c(&p.accent)))
                                            .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(p.c(&p.text_primary)).child("Rename session"))
                                    )
                                    .child(
                                        div().id("rename-modal-close").cursor_pointer().p_1().rounded(px(4.))
                                            .hover(|s| s.bg(p.c(&p.bg_hover)))
                                            .on_click(cx.listener(|_this, _, _, cx| close_rename_modal(cx)))
                                            .child(icon("x", 13., p.c(&p.text_muted)))
                                    )
                            )
                            .child(
                                div().w_full()
                                    .child(Input::new(&ent).small().w_full().appearance(true).bordered(true))
                            )
                            .child(
                                div().w_full().flex().flex_row().justify_end().gap_2()
                                    .child(
                                        div().id("rename-modal-cancel").cursor_pointer().px_3().py_1p5().rounded(px(5.))
                                            .bg(p.c(&p.bg_card)).border_1().border_color(p.c(&p.border_subtle))
                                            .hover(|s| s.bg(p.c(&p.bg_hover)))
                                            .on_click(cx.listener(|_this, _, _, cx| close_rename_modal(cx)))
                                            .child(div().text_size(px(11.5)).text_color(p.c(&p.text_secondary)).child("Cancel"))
                                    )
                                    .child(
                                        div().id("rename-modal-ok").cursor_pointer().px_3().py_1p5().rounded(px(5.))
                                            .bg(p.c(&p.accent))
                                            .hover(|s| s.bg(p.c(&p.accent)))
                                            .on_click(cx.listener(|this, _, _, cx| submit_rename_from_ui(this, cx)))
                                            .child(div().text_size(px(11.5)).font_weight(FontWeight::SEMIBOLD).text_color(p.c(&p.bg_base)).child("Save"))
                                    )
                            )
                    )
            )
            .into_any_element()
    )
}

thread_local! {
    static RENAME_MODAL_INITIALIZED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
