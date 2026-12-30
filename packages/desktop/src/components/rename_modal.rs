//! Session rename modal (triggered by double-clicking a session in Sidebar).
//! Standalone modal rendered at root overlay layer; queues confirmed rename action for state layer.

use std::cell::{Cell, RefCell};
use gpui_kit::{
    deferred, div, prelude::*, px, AnyElement, App, Context, Entity, FocusHandle, FontWeight,
    Window,
};
use gpui_kit::component::input::{Input, InputEvent, InputState};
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
    static RENAME_MODAL_FOCUS: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
    static RENAME_ACTIONS: RefCell<Vec<RenameModalAction>> = const { RefCell::new(Vec::new()) };
    static RENAME_MODAL_INITIALIZED: Cell<bool> = const { Cell::new(false) };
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

fn ensure_input_in_app(window: &mut Window, cx: &mut App) -> Entity<InputState> {
    if let Some(e) = RENAME_INPUT.with(|i| i.borrow().clone()) {
        return e;
    }
    let ent = cx.new(|cx| {
        InputState::new(window, cx).placeholder(crate::i18n::tr("rename.session_placeholder"))
    });
    cx.subscribe(&ent, |emitter, ev: &InputEvent, cx| {
        if matches!(ev, InputEvent::PressEnter { .. }) {
            let val = emitter.read(cx).value().to_string().trim().to_string();
            if !val.is_empty() {
                if let Some((idx, _)) = RENAME_TARGET.with(|t| t.borrow().clone()) {
                    RENAME_ACTIONS.with(|a| {
                        a.borrow_mut().push(RenameModalAction::Confirm {
                            agent_idx: idx,
                            new_name: val,
                        });
                    });
                    RENAME_TARGET.with(|t| *t.borrow_mut() = None);
                    RENAME_MODAL_INITIALIZED.with(|f| f.set(false));
                    crate::MAIN_APP.with(|m| {
                        if let Some(ref w) = *m.borrow() {
                            let _ = w.update(cx, |_a, c| c.notify());
                        }
                    });
                    cx.refresh_windows();
                }
            }
        }
    })
    .detach();
    RENAME_INPUT.with(|i| *i.borrow_mut() = Some(ent.clone()));
    ent
}

#[derive(gpui_kit::IntoElement)]
struct RenameInputHost {
    initial: String,
}

impl RenderOnce for RenameInputHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let ent = ensure_input_in_app(window, cx);
        crate::i18n_gpui::sync_input_placeholder(&ent, "rename.session_placeholder", window, cx);
        let needs_init = RENAME_MODAL_INITIALIZED.with(|f| !f.replace(true));
        if needs_init {
            let initial = self.initial;
            ent.update(cx, |s, c| {
                s.set_value(initial, window, c);
                s.focus(window, c);
                s.select_all(window, c);
            });
        }
        Input::new(&ent).small().w_full().appearance(true).bordered(true)
    }
}

fn submit_rename_from_ui(_this: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    if let Some((idx, _)) = RENAME_TARGET.with(|t| t.borrow().clone()) {
        let val = RENAME_INPUT.with(|i| i.borrow().clone())
            .map(|e| e.read(cx).value().to_string().trim().to_string())
            .unwrap_or_default();
        if !val.is_empty() {
            RENAME_ACTIONS.with(|a| {
                a.borrow_mut().push(RenameModalAction::Confirm {
                    agent_idx: idx,
                    new_name: val,
                });
            });
            RENAME_TARGET.with(|t| *t.borrow_mut() = None);
            RENAME_MODAL_INITIALIZED.with(|f| f.set(false));
            cx.notify();
        }
    }
}

pub fn render_rename_modal(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> Option<AnyElement> {
    let (_idx, cur_name) = RENAME_TARGET.with(|t| t.borrow().clone())?;
    let p = app.theme().clone();
    let modal_fh = RENAME_MODAL_FOCUS.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    });

    Some(
        deferred(
            div()
                .id("rename-modal-root")
                .absolute()
                .inset_0()
                .occlude()
                .track_focus(&modal_fh)
                .on_scroll(|_ev, _w, cx| cx.stop_propagation())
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
                        .absolute()
                        .inset_0()
                        .occlude()
                        .p(px(16.))
                        .bg(gpui_kit::hsla(0., 0., 0.04, 0.62))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                        .on_click(cx.listener(|_this, _, _, cx| close_rename_modal(cx)))
                        .child(
                            div()
                                .id("rename-modal-card")
                                .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                                .w_full()
                                .max_w(px(360.))
                                .rounded(px(8.))
                                .bg(p.c(&p.bg_elevated))
                                .border_1()
                                .border_color(p.c(&p.border_strong))
                                .shadow_lg()
                                .p_4()
                                .flex()
                                .flex_col()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_2()
                                                .child(icon("pencil", 13., p.c(&p.accent)))
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.c(&p.text_primary))
                                                        .child(crate::i18n::tr("rename.title")),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("rename-modal-close")
                                                .cursor_pointer()
                                                .p_1()
                                                .rounded(px(4.))
                                                .hover(|s| s.bg(p.c(&p.bg_hover)))
                                                .tooltip(crate::i18n_gpui::tr_tooltip("common.close"))
                                                .on_click(cx.listener(|_this, _, _, cx| close_rename_modal(cx)))
                                                .child(icon("x", 13., p.c(&p.text_muted))),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .child(RenameInputHost { initial: cur_name }),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .justify_end()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id("rename-modal-cancel")
                                                .cursor_pointer()
                                                .px_3()
                                                .py_1p5()
                                                .rounded(px(5.))
                                                .bg(p.c(&p.bg_card))
                                                .border_1()
                                                .border_color(p.c(&p.border_subtle))
                                                .hover(|s| s.bg(p.c(&p.bg_hover)))
                                                .on_click(cx.listener(|_this, _, _, cx| close_rename_modal(cx)))
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(p.c(&p.text_secondary))
                                                        .child(crate::i18n::tr("common.cancel")),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("rename-modal-ok")
                                                .cursor_pointer()
                                                .px_3()
                                                .py_1p5()
                                                .rounded(px(5.))
                                                .bg(p.c(&p.accent))
                                                .hover(|s| s.bg(p.c(&p.accent)))
                                                .on_click(cx.listener(|this, _, _, cx| submit_rename_from_ui(this, cx)))
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(p.c(&p.bg_base))
                                                        .child(crate::i18n::tr("common.save")),
                                                ),
                                        ),
                                ),
                        ),
                ),
        )
        .with_priority(130)
        .into_any_element(),
    )
}
