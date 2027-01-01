//! Heartbeat and cron scheduled-job management panel.
//!
//! Visual contract:
//! - Left circular ring is a tactile enable/pause switch (accent ring + core dot
//!   when active, quiet hollow ring when paused).
//! - Schedule and next-run time stay exact on the second line (`interval_label`
//!   and `next_run_label` are never compressed into vague labels; long lines
//!   truncate horizontally rather than wrapping).
//! - All user intents are emitted through `take_heartbeat_actions()` so the
//!   main app can bridge them to `AgentConnection` (`setHeartbeat`,
//!   `manageHeartbeat`, `listHeartbeats`, `listCronJobs`) without coupling this
//!   file to `state.rs` or `layout.rs`.
//!
//! Backend mapping notes (from `core/cron-jobs.ts` and `agent-connection/types.ts`):
//! - Official job statuses are `"active" | "paused" | "completed" | "cancelled"`.
//!   `HeartbeatItem.enabled` maps to `status == "active"`; toggling maps to
//!   `manageHeartbeat(activeSessionId, id, "pause" | "resume")` or
//!   `updateHeartbeat("pause" | "resume")` for the session heartbeat.
//! - Deleting maps to `manageHeartbeat(..., "stop")` / `updateHeartbeat("clear")`.
//! - Creation pushes `Create { label, interval_secs }`; the main app can format
//!   the canonical TUI schedule text `every <interval_secs>s` (minimum interval
//!   enforced by `parseAgentCronSchedule` is 10 seconds) and pass it to
//!   `connection.setHeartbeat(schedule, label)` or `connection.prompt("/heartbeat ...")`.

use std::cell::{Cell, RefCell};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use crate::components::scroll_scope::ScopedScrollableElement;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    deferred, div, prelude::*, px, AnyElement, App, Context, Entity, FocusHandle, FontWeight, Hsla,
    KeyDownEvent, MouseButton, SharedString, Window,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";

#[derive(Clone, Debug)]
pub struct HeartbeatItem {
    pub id: String,
    pub label: String,
    pub interval_label: String,
    pub enabled: bool,
    pub next_run_label: String,
    pub last_status: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeartbeatAction {
    Toggle(String, bool),
    Delete(String),
    RunNow(String),
    Create { label: String, interval_secs: u64 },
    Refresh,
}

struct HeartbeatUi {
    inputs: Option<(Entity<InputState>, Entity<InputState>)>,
    form_open: bool,
}

thread_local! {
    static HB_UI: RefCell<HeartbeatUi> = RefCell::new(HeartbeatUi {
        inputs: None,
        form_open: false,
    });
    static HB_ACTIONS: RefCell<Vec<HeartbeatAction>> = const { RefCell::new(Vec::new()) };
    static HB_FOCUS: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
    static HB_FORM_FOCUS_PENDING: Cell<bool> = const { Cell::new(false) };
}

#[derive(gpui_kit::IntoElement)]
struct HeartbeatInputHost {
    ent: Entity<InputState>,
    placeholder_key: &'static str,
    cleanable: bool,
    focus_when_pending: bool,
    bg: Hsla,
    border_color: Hsla,
}

impl RenderOnce for HeartbeatInputHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        crate::i18n_gpui::sync_input_placeholder(&self.ent, self.placeholder_key, window, cx);
        if self.focus_when_pending && HB_FORM_FOCUS_PENDING.with(|f| f.replace(false)) {
            self.ent.update(cx, |s, c| s.focus(window, c));
        }
        Input::new(&self.ent)
            .xsmall()
            .w_full()
            .h(px(25.))
            .appearance(true)
            .bordered(true)
            .cleanable(self.cleanable)
            .bg(self.bg)
            .border_color(self.border_color)
            .text_size(px(11.))
    }
}

pub fn take_heartbeat_actions() -> Vec<HeartbeatAction> {
    HB_ACTIONS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

fn push_action(action: HeartbeatAction) {
    HB_ACTIONS.with(|q| q.borrow_mut().push(action));
}

fn with_alpha(mut c: Hsla, a: f32) -> Hsla {
    c.a = a;
    c
}

fn tip(label: String) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

fn clear_input(ent: &Entity<InputState>, cx: &mut Context<PrimeAgentApp>) {
    for h in cx.windows() {
        let e2 = ent.clone();
        if h.update(cx, |_v, window, app_cx| {
            e2.update(app_cx, |s, cx| s.set_value("", window, cx));
        })
        .is_ok()
        {
            break;
        }
    }
}

fn reset_label_to_default(ent: &Entity<InputState>, cx: &mut Context<PrimeAgentApp>) {
    for h in cx.windows() {
        let e2 = ent.clone();
        if h.update(cx, |_v, window, app_cx| {
            e2.update(app_cx, |s, cx| s.set_value("5", window, cx));
        })
        .is_ok()
        {
            break;
        }
    }
}

fn ensure_inputs_with_window(
    window: &mut Window,
    cx: &mut Context<PrimeAgentApp>,
) -> (Entity<InputState>, Entity<InputState>) {
    if let Some(existing) = HB_UI.with(|u| u.borrow().inputs.clone()) {
        return existing;
    }
    let label_ent = cx.new(|cx| {
        InputState::new(window, cx).placeholder(crate::i18n::tr("heartbeat.placeholder"))
    });
    let interval_ent = cx.new(|cx| {
        let mut s = InputState::new(window, cx)
            .placeholder(crate::i18n::tr("heartbeat.minutes_placeholder"));
        s.set_value("5", window, cx);
        s
    });
    for ent in [&label_ent, &interval_ent] {
        let l_ent = label_ent.clone();
        let i_ent = interval_ent.clone();
        cx.subscribe(ent, move |this, _emitter, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                submit_create_form(&l_ent, &i_ent, this, cx);
            }
        })
        .detach();
    }
    HB_UI.with(|u| u.borrow_mut().inputs = Some((label_ent.clone(), interval_ent.clone())));
    (label_ent, interval_ent)
}

fn ensure_inputs(cx: &mut Context<PrimeAgentApp>) -> Option<(Entity<InputState>, Entity<InputState>)> {
    if let Some(existing) = HB_UI.with(|u| u.borrow().inputs.clone()) {
        return Some(existing);
    }
    for h in cx.windows() {
        let created = h.update(cx, |_v, window, cx_app| {
            let label = cx_app.new(|cx| {
                InputState::new(window, cx).placeholder(crate::i18n::tr("heartbeat.placeholder"))
            });
            let interval = cx_app.new(|cx| {
                let mut s = InputState::new(window, cx)
                    .placeholder(crate::i18n::tr("heartbeat.minutes_placeholder"));
                s.set_value("5", window, cx);
                s
            });
            (label, interval)
        });
        if let Ok((label_ent, interval_ent)) = created {
            for ent in [&label_ent, &interval_ent] {
                let l_ent = label_ent.clone();
                let i_ent = interval_ent.clone();
                cx.subscribe(ent, move |this, _emitter, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        submit_create_form(&l_ent, &i_ent, this, cx);
                    }
                })
                .detach();
            }
            HB_UI.with(|u| u.borrow_mut().inputs = Some((label_ent.clone(), interval_ent.clone())));
            return Some((label_ent, interval_ent));
        }
    }
    None
}

fn parse_interval_minutes(raw: &str) -> Option<u64> {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    // Input is minutes by default; match multi-character unit suffixes before single-char `s`/`m`/`h`.
    let (num_str, mult_secs) = [
        ("seconds", 1.0), ("second", 1.0), ("secs", 1.0), ("sec", 1.0),
        ("minutes", 60.0), ("minute", 60.0), ("mins", 60.0), ("min", 60.0),
        ("hours", 3600.0), ("hour", 3600.0), ("hrs", 3600.0), ("hr", 3600.0),
        ("s", 1.0), ("m", 60.0), ("h", 3600.0),
    ]
    .iter()
    .find_map(|&(suffix, mult)| t.strip_suffix(suffix).map(|s| (s.trim(), mult)))
    .unwrap_or((t.as_str(), 60.0));
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    // `parseAgentCronSchedule` rejects recurring intervals below 10 seconds.
    Some(((val * mult_secs).round() as u64).clamp(10, 31_536_000))
}

fn submit_create_form(
    label_ent: &Entity<InputState>,
    interval_ent: &Entity<InputState>,
    _this: &mut PrimeAgentApp,
    cx: &mut Context<PrimeAgentApp>,
) {
    let label = label_ent.read(cx).value().to_string().trim().to_string();
    let interval_text = interval_ent.read(cx).value().to_string();
    if label.is_empty() {
        return;
    }
    if let Some(secs) = parse_interval_minutes(&interval_text) {
        push_action(HeartbeatAction::Create {
            label,
            interval_secs: secs,
        });
        clear_input(label_ent, cx);
        reset_label_to_default(interval_ent, cx);
        HB_UI.with(|u| u.borrow_mut().form_open = false);
        cx.notify();
    }
}

fn icon_btn(
    id: String,
    icon_name: &'static str,
    icon_color: Hsla,
    hover_bg: Hsla,
    tooltip_text: &'static str,
    size: f32,
    icon_size: f32,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(SharedString::from(id))
        .w(px(size))
        .h(px(size))
        .flex_shrink_0()
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(tip(tooltip_text.to_string()))
        .child(icon(icon_name, icon_size, icon_color))
}

fn render_row(item: &HeartbeatItem, p: &ThemePalette) -> gpui_kit::Div {
    let id_toggle = format!("hb-toggle-{}", item.id);
    let id_run = format!("hb-run-{}", item.id);
    let id_del = format!("hb-del-{}", item.id);

    let accent = p.c(&p.accent);
    let border_strong = p.c(&p.border_strong);
    let bg_hover = p.c(&p.bg_hover);
    let card_bg = p.c(&p.bg_card);
    let muted = p.c(&p.text_muted);
    let faint = p.c(&p.text_faint);
    let text_primary = p.c(&p.text_primary);

    // Left switch: accent ring + solid center when enabled, hollow dark ring when paused.
    let ring_color = if item.enabled { accent } else { border_strong };
    let id_for_toggle = item.id.clone();
    let next_enabled = !item.enabled;
    let toggle_tip = if item.enabled { "Pause heartbeat" } else { "Resume heartbeat" };
    let switch = div()
        .id(SharedString::from(id_toggle))
        .w(px(22.))
        .h(px(22.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .rounded_full()
        .hover(move |s| s.bg(bg_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            push_action(HeartbeatAction::Toggle(id_for_toggle.clone(), next_enabled));
            cx.refresh_windows();
        })
        .tooltip(tip(toggle_tip.to_string()))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .rounded_full()
                .border(px(1.5))
                .border_color(ring_color)
                .flex()
                .items_center()
                .justify_center()
                .when(item.enabled, |d| {
                    d.child(div().w(px(6.)).h(px(6.)).rounded_full().bg(ring_color))
                }),
        );

    // Last-run status indicator color: running = running/accent, error = error, ok = success.
    let status_col = match item.last_status.as_str() {
        "running" => Some(p.c(&p.running)),
        "error" => Some(p.c(&p.error)),
        "ok" => Some(p.c(&p.success)),
        _ => None,
    };

    // Second line: exact interval_label + separator "/" + next_run_label (never middot).
    let mut meta_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .whitespace_nowrap()
        .overflow_hidden()
        .text_size(px(10.5))
        .text_color(muted);

    let interval_text = item.interval_label.clone();
    meta_row = meta_row.child(
        div()
            .min_w_0()
            .flex_shrink(1.0)
            .truncate()
            .font_family(MONO_FONT)
            .child(if interval_text.is_empty() { "--".to_string() } else { interval_text }),
    );

    if !item.next_run_label.is_empty() {
        meta_row = meta_row
            .child(div().flex_shrink_0().text_color(faint).child("/"))
            .child(
                div()
                    .min_w_0()
                    .flex_shrink(1.0)
                    .truncate()
                    .font_family(MONO_FONT)
                    .child(item.next_run_label.clone()),
            );
    }

    // Kind icon: clock for cron, activity for heartbeat (visual kind distinction).
    let kind_icon = if item.kind == "cron" { "clock" } else { "activity" };

    let label_col = if item.enabled { text_primary } else { muted };
    let label_text = item.label.clone();

    let id_run_for_click = item.id.clone();
    let run_btn = icon_btn(
        id_run,
        "play",
        muted,
        bg_hover,
        "Run now",
        22.,
        11.,
    )
    .on_click(move |_, _, cx| {
        cx.stop_propagation();
        push_action(HeartbeatAction::RunNow(id_run_for_click.clone()));
        cx.refresh_windows();
    });

    let id_del_for_click = item.id.clone();
    let err_col = p.c(&p.error);
    let mut del_icon_col = err_col;
    del_icon_col.a = 0.72;
    let del_btn = icon_btn(
        id_del,
        "x",
        del_icon_col,
        with_alpha(err_col, 0.18),
        crate::i18n::tr("common.delete"),
        22.,
        12.,
    )
    .on_click(move |_, _, cx| {
        cx.stop_propagation();
        push_action(HeartbeatAction::Delete(id_del_for_click.clone()));
        cx.refresh_windows();
    });

    let meta_with_kind = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(icon(kind_icon, 11., if item.enabled { accent } else { faint }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(label_col)
                        .whitespace_nowrap()
                        .truncate()
                        .child(label_text),
                )
                .when_some(status_col, |d, col| {
                    d.child(div().w(px(5.)).h(px(5.)).rounded_full().bg(col).flex_shrink_0())
                }),
        )
        .child(meta_row);

    let mut row = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .px(px(8.))
        .py(px(7.))
        .rounded(px(6.))
        .bg(card_bg)
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .hover(move |s| s.border_color(border_strong))
        .child(switch)
        .child(div().flex_1().min_w_0().child(meta_with_kind));

    row = row.child(
        div()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.))
            .child(run_btn)
            .child(del_btn),
    );
    row
}

pub fn render_heartbeat_panel(
    items: &[HeartbeatItem],
    loading: bool,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let _ = ensure_inputs(cx);
    let inputs = HB_UI.with(|u| u.borrow().inputs.clone());
    let form_open = HB_UI.with(|u| u.borrow().form_open);

    let accent = p.c(&p.accent);
    let muted = p.c(&p.text_muted);
    let bg_hover = p.c(&p.bg_hover);
    let border_subtle = p.c(&p.border_subtle);

    let plus_btn = div()
        .id("hb-toolbar-add")
        .w(px(24.))
        .h(px(24.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(if form_open { accent } else { muted })
        .bg(if form_open { p.c(&p.bg_active) } else { p.c(&p.bg_card) })
        .hover(move |s| s.bg(bg_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_this, _, window, cx| {
            cx.stop_propagation();
            let now_open = HB_UI.with(|u| {
                let mut u = u.borrow_mut();
                u.form_open = !u.form_open;
                u.form_open
            });
            if now_open {
                let (label_ent, _) = ensure_inputs_with_window(window, cx);
                label_ent.update(cx, |s, c| s.focus(window, c));
                HB_FORM_FOCUS_PENDING.with(|f| f.set(true));
            } else {
                HB_FORM_FOCUS_PENDING.with(|f| f.set(false));
            }
            cx.notify();
        }))
        .tooltip(crate::i18n_gpui::tr_tooltip("heartbeat.new"))
        .child(icon("plus", 13., if form_open { accent } else { muted }));

    let refresh_btn = icon_btn(
        "hb-toolbar-refresh".to_string(),
        "refresh",
        muted,
        bg_hover,
        crate::i18n::tr("common.refresh"),
        24.,
        12.5,
    )
    .on_click(cx.listener(|_this, _, _, cx| {
        cx.stop_propagation();
        push_action(HeartbeatAction::Refresh);
        cx.notify();
    }));

    // Toolbar: pulse icon + count badge on the left, + and refresh on the right.
    let count_label = items.len().to_string();
    let toolbar = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(2.))
        .pb(px(6.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(icon("activity", 14., accent))
                .when(!items.is_empty(), |d| {
                    d.child(
                        div()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(p.c(&p.bg_hover))
                            .font_family(MONO_FONT)
                            .text_size(px(10.))
                            .text_color(muted)
                            .child(count_label),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .child(refresh_btn)
                .child(plus_btn),
        );

    let mut body = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.));

    if form_open {
        if let Some((label_ent, interval_ent)) = inputs.clone() {
            let input_bg = p.c(&p.bg_input);
            let border_str = p.c(&p.border_strong);
            let label_for_btn = label_ent.clone();
            let interval_for_btn = interval_ent.clone();

            let confirm_btn = div()
                .id("hb-create-confirm")
                .h(px(25.))
                .px(px(8.))
                .rounded(px(4.))
                .bg(accent)
                .hover(move |s| s.bg(p.c(&p.accent).alpha(0.85)))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    submit_create_form(&label_for_btn, &interval_for_btn, this, cx);
                }))
                .tooltip(crate::i18n_gpui::tr_tooltip("heartbeat.create"))
                .child(icon("check", 12., p.c(&p.bg_base)));

            let cancel_btn = div()
                .id("hb-create-cancel")
                .w(px(25.))
                .h(px(25.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(bg_hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|_this, _, _, cx| {
                    cx.stop_propagation();
                    HB_UI.with(|u| u.borrow_mut().form_open = false);
                    HB_FORM_FOCUS_PENDING.with(|f| f.set(false));
                    cx.notify();
                }))
                .tooltip(crate::i18n_gpui::tr_tooltip("common.cancel"))
                .child(icon("x", 12., muted));

            // Compact inline create block: label row + interval row with "min" suffix + confirm.
            body = body.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .p(px(8.))
                    .rounded(px(6.))
                    .bg(p.c(&p.bg_elevated))
                    .border_1()
                    .border_color(border_str)
                    .child(HeartbeatInputHost {
                        ent: label_ent,
                        placeholder_key: "heartbeat.placeholder",
                        cleanable: true,
                        focus_when_pending: true,
                        bg: input_bg,
                        border_color: border_subtle,
                    })
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(HeartbeatInputHost {
                                        ent: interval_ent,
                                        placeholder_key: "heartbeat.minutes_placeholder",
                                        cleanable: false,
                                        focus_when_pending: false,
                                        bg: input_bg,
                                        border_color: border_subtle,
                                    }),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.5))
                                    .text_color(muted)
                                    .child("min"),
                            )
                            .child(confirm_btn)
                            .child(cancel_btn),
                    ),
            );
        }
    }

    if loading && items.is_empty() {
        body = body.child(
            div()
                .w_full()
                .h(px(76.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(icon("refresh", 16., muted))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(muted)
                        .child(crate::i18n::tr("common.loading")),
                ),
        );
    } else if items.is_empty() {
        body = body.child(
            div()
                .w_full()
                .h(px(84.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(icon("clock", 20., p.c(&p.text_faint)))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(muted)
                        .child(crate::i18n::tr("heartbeat.empty")),
                ),
        );
    } else {
        let mut list = div()
            .w_full()
            .max_h(px(360.))
            .overflow_y_scrollbar_id(SharedString::from("hb-items-scroll"))
            .flex()
            .flex_col()
            .gap(px(5.))
            .pr(px(2.));
        for item in items {
            list = list.child(render_row(item, p));
        }
        body = body.child(list);
    }

    let hb_fh = HB_FOCUS.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    });

    deferred(
        div()
            .id("heartbeat-panel-card")
            .occlude()
            .w_full()
            .flex()
            .flex_col()
            .p(px(8.))
            .rounded(px(8.))
            .bg(p.c(&p.bg_base))
            .border_1()
            .border_color(border_subtle)
            .track_focus(&hb_fh)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .capture_action(cx.listener(
                |this, _: &gpui_kit::component::input::Escape, _w, cx| {
                    let closed_form = HB_UI.with(|u| {
                        let mut u = u.borrow_mut();
                        if u.form_open {
                            u.form_open = false;
                            true
                        } else {
                            false
                        }
                    });
                    if closed_form {
                        HB_FORM_FOCUS_PENDING.with(|f| f.set(false));
                    } else {
                        this.heartbeat_panel_open = false;
                    }
                    cx.stop_propagation();
                    cx.notify();
                },
            ))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    let closed_form = HB_UI.with(|u| {
                        let mut u = u.borrow_mut();
                        if u.form_open {
                            u.form_open = false;
                            true
                        } else {
                            false
                        }
                    });
                    if closed_form {
                        HB_FORM_FOCUS_PENDING.with(|f| f.set(false));
                    } else {
                        this.heartbeat_panel_open = false;
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(toolbar)
            .child(body),
    )
    .with_priority(110)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::parse_interval_minutes;

    #[test]
    fn parse_interval_minutes_accepts_plural_and_singular_units() {
        assert_eq!(parse_interval_minutes("5"), Some(300));
        assert_eq!(parse_interval_minutes("5m"), Some(300));
        assert_eq!(parse_interval_minutes("5 mins"), Some(300));
        assert_eq!(parse_interval_minutes("5 minutes"), Some(300));
        assert_eq!(parse_interval_minutes("2 hrs"), Some(7200));
        assert_eq!(parse_interval_minutes("2 hours"), Some(7200));
        assert_eq!(parse_interval_minutes("30 secs"), Some(30));
        assert_eq!(parse_interval_minutes("1s"), Some(10));
        assert_eq!(parse_interval_minutes("0"), None);
        assert_eq!(parse_interval_minutes("-5"), None);
        assert_eq!(parse_interval_minutes("NaN"), None);
    }
}
