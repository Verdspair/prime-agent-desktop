//! Live Agent Activity Waterfall: multi-agent parallel execution lanes on one shared timeline.
//!
//! Why this exists (GUI surpassing TUI):
//! - In the TUI (`/agents` / `Alt+A`), inspecting a child session tears down the current
//!   conversation UI and attaches to another session, so only ONE session's timeline is
//!   observable at a time (`tui-100-parity-audit.md` 4.2). A trace or waterfall in that
//!   single-session view cannot show parallel children side by side.
//! - This component draws the root agent and all child / sibling agents on ONE aligned
//!   time ruler. You can see who is computing, who is executing Python, who is messaging,
//!   who is idle, and who is blocked on a long span, without switching sessions.
//! - Trace model follows the span conventions from `pi-gui` Trace extension (model call =
//!   request to response end, tool = tool_execution_start..end, nested/parent spans as
//!   separate bars) and the GUI plan's real `session.event` trace data requirement
//!   (`ui-mock-sweep-audit.md` 5.5: never synthesize fake spans).
//!
//! Session isolation & focus binding (per `inspect-ux-report.md`):
//! - Every lane belongs to its own `session_id`; spans in one lane are never merged with
//!   another session's spans. Focus state is not stored inside this component (the caller
//!   renders the lanes that belong to the target session(s)).
//! - Clicking a lane's name emits `WaterfallAction::FocusAgent(agent_idx)` so the main app
//!   can switch focus or lock an Inspect pane to that Agent (Follow Focus vs Locked Target).
//! - Clicking a span bar emits `WaterfallAction::InspectSpan { agent_idx, span_id }` for
//!   detail inspection of that model call, Python cell, or tool call.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    canvas, div, ease_in_out, prelude::*, px, relative, Animation, AnimationExt, AnyElement,
    Bounds, FontWeight, Hsla, MouseButton, Pixels, SharedString,
};

use crate::icons::icon;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";
const LABEL_W: f32 = 200.0;
const LANE_H: f32 = 34.0;
const RULER_H: f32 = 22.0;
const MIN_SPAN_LABEL_W: f32 = 40.0;
const TAIL_OFFSET_PX: f32 = 5.0;

thread_local! {
    static WATERFALL_ACTIONS: RefCell<Vec<WaterfallAction>> = RefCell::new(Vec::new());
    static WATERFALL_MEASURED_W: Cell<f32> = const { Cell::new(0.0) };
}

#[derive(Clone, Debug)]
pub struct SpanBar {
    pub span_id: String,
    /// "model" | "python" | "tool" | "message" | "wait" (unknown kinds render as model-style)
    pub kind: String,
    pub label: String,
    /// Millisecond offset relative to the start of the visible window.
    pub start_ms: i64,
    /// Duration in ms; for a running span pass elapsed-ms so far with `is_live = true`.
    pub duration_ms: i64,
    /// True while the span is still running.
    pub is_live: bool,
    pub is_error: bool,
}

#[derive(Clone, Debug)]
pub struct AgentLane {
    pub session_id: String,
    pub agent_idx: usize,
    pub name: String,
    pub model: String,
    /// "root" | "child" | "sibling"
    pub role: String,
    pub is_streaming: bool,
    /// Exact context percentage ("34%" or "--%" when unknown).
    pub context_label: String,
    pub spans: Vec<SpanBar>,
}

#[derive(Clone, Debug)]
pub enum WaterfallAction {
    FocusAgent(usize),
    InspectSpan { agent_idx: usize, #[allow(dead_code)] span_id: String },
}

pub fn take_waterfall_actions() -> Vec<WaterfallAction> {
    WATERFALL_ACTIONS.with(|q| q.borrow_mut().drain(..).collect())
}

fn push_action(action: WaterfallAction) {
    WATERFALL_ACTIONS.with(|q| q.borrow_mut().push(action));
}

fn tip(label: String) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

fn alpha(c: Hsla, a: f32) -> Hsla {
    c.alpha(a.clamp(0.0, 1.0))
}

/// Indentation and connector style for role; never renders role text labels.
fn lane_indent(role: &str) -> f32 {
    match role {
        "child" => 18.0,
        "sibling" => 32.0,
        _ => 0.0,
    }
}

/// Format milliseconds for the time ruler: integer seconds when clean, one decimal otherwise.
fn format_tick_ms(ms: i64) -> String {
    if ms <= 0 {
        return "0s".to_string();
    }
    if ms % 1000 == 0 {
        format!("{}s", ms / 1000)
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// Format span duration precisely for tooltips.
fn format_duration_ms(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 1000 {
        format!("{}ms", ms)
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

pub fn render_activity_waterfall(
    lanes: &[AgentLane],
    window_duration_ms: i64,
    p: &ThemePalette,
    _cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    // Session id per lane is used to scope bars to their own lane; no cross-session spans
    // are ever injected or merged inside a lane.
    let win_ms = window_duration_ms.max(1);

    let accent = p.c(&p.accent);
    let python_col = p.c(&p.sibling);
    let tool_col = p.c(&p.agent_msg);
    let err_col = p.c(&p.error);
    let msg_col = p.c(&p.text_secondary);
    let muted = p.c(&p.text_muted);
    let faint = p.c(&p.text_faint);
    let border_subtle = p.c(&p.border_subtle);
    let grid_col = alpha(p.c(&p.border_subtle), 0.35);
    let hover_bg = alpha(p.c(&p.bg_hover), 0.75);

    // Measure actual pane width (not window width) via canvas prepaint; bars and grid ticks
    // use GPUI fractional `relative(frac)` layout so timelines always fit 100% inside the pane.
    let measured_w = WATERFALL_MEASURED_W.with(|c| c.get());
    let label_w = if measured_w > 40.0 {
        if measured_w < 460.0 {
            (measured_w * 0.38).clamp(112.0, LABEL_W)
        } else {
            LABEL_W
        }
    } else {
        150.0
    };
    let est_track_w = if measured_w > 40.0 {
        (measured_w - label_w - 16.0).max(96.0)
    } else {
        220.0
    };
    let compact_ruler = est_track_w < 230.0;

    // Shared vertical grid lines + time ruler (6 ticks = 5 equal intervals).
    let ticks: Vec<String> = (0..=5)
        .map(|i| format_tick_ms(win_ms.saturating_mul(i as i64) / 5))
        .collect();

    let mut ruler_row = div()
        .id("awf-ruler")
        .flex_shrink_0()
        .w_full()
        .h(px(RULER_H))
        .flex()
        .flex_row()
        .items_end();

    ruler_row = ruler_row.child(
        div()
            .w(px(label_w))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .pr(px(8.))
            .pl(px(6.))
            .child(
                icon("activity", 11., accent),
            )
            .child(
                div()
                    .text_size(px(9.5))
                    .font_family(MONO_FONT)
                    .text_color(alpha(faint, 0.85))
                    .child("lanes"),
            ),
    );

    let mut ruler_track = div()
        .relative()
        .flex_1()
        .h_full()
        .min_w_0()
        .overflow_hidden();

    // Grid line overlay spanning ruler + lanes uses fractional positioning so ticks never clip.
    for i in 0..=5 {
        let frac = i as f32 / 5.0;
        let tick_mark = if i == 5 {
            div()
                .absolute()
                .right(px(0.))
                .bottom(px(0.))
                .w(px(1.))
                .h(px(5.))
                .bg(alpha(border_subtle, 0.9))
        } else {
            div()
                .absolute()
                .left(relative(frac))
                .bottom(px(0.))
                .w(px(1.))
                .h(px(5.))
                .bg(alpha(border_subtle, 0.9))
        };
        ruler_track = ruler_track.child(tick_mark);

        let show_tick_label = !compact_ruler || i == 0 || i == 2 || i == 5;
        if show_tick_label {
            let label_el = div()
                .absolute()
                .top(px(2.))
                .text_size(px(10.))
                .font_family(MONO_FONT)
                .text_color(muted)
                .whitespace_nowrap()
                .child(ticks[i].clone());
            let label_el = if i == 0 {
                label_el.left(px(2.))
            } else if i == 5 {
                label_el.right(px(2.))
            } else {
                label_el.left(relative(frac)).pl(px(3.))
            };
            ruler_track = ruler_track.child(label_el);
        }
    }
    ruler_row = ruler_row.child(ruler_track);

    let mut body = div()
        .id("awf-lanes")
        .flex_shrink_0()
        .w_full()
        .flex()
        .flex_col()
        .relative();

    if lanes.is_empty() {
        body = body.child(
            div()
                .w_full()
                .h(px(LANE_H * 2.0))
                .flex()
                .items_center()
                .justify_center()
                .relative()
                .child(empty_cursor_line(LANE_H * 2.0, accent))
                .child(
                    div()
                        .px(px(8.))
                        .py(px(2.))
                        .rounded(px(3.))
                        .bg(alpha(p.c(&p.bg_card), 0.9))
                        .text_size(px(10.5))
                        .text_color(faint)
                        .child("No active agent sessions"),
                ),
        );
    } else {
        for (lane_pos, lane) in lanes.iter().enumerate() {
            let sid_safe: String = lane
                .session_id
                .chars()
                .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
                .take(16)
                .collect();
            let row_id = SharedString::from(format!(
                "awf-row-{}-{}-{}",
                sid_safe, lane.agent_idx, lane_pos
            ));
            let label_id = SharedString::from(format!(
                "awf-label-{}-{}-{}",
                sid_safe, lane.agent_idx, lane_pos
            ));
            let track_id = SharedString::from(format!(
                "awf-track-{}-{}-{}",
                sid_safe, lane.agent_idx, lane_pos
            ));

            let is_root = lane.role == "root";
            let indent = lane_indent(&lane.role);
            let agent_idx = lane.agent_idx;
            let lane_name = if lane.name.is_empty() {
                format!("agent-{}", lane.agent_idx)
            } else {
                lane.name.clone()
            };
            let session_short = lane.session_id.clone();
            let model_name = lane.model.clone();

            let dot_col = if lane.is_streaming { accent } else { muted };
            let ctx_col = if lane.context_label == "--%" {
                faint
            } else {
                muted
            };
            let name_col = if lane.is_streaming {
                p.c(&p.text_primary)
            } else {
                p.c(&p.text_secondary)
            };

            let tip_text = if model_name.is_empty() {
                if session_short.is_empty() {
                    lane_name.clone()
                } else {
                    format!("{}\nsession {}", lane_name, session_short)
                }
            } else if session_short.is_empty() {
                format!("{}\n{}", lane_name, model_name)
            } else {
                format!("{}\n{}\nsession {}", lane_name, model_name, session_short)
            };

            // Tree connector geometry (pure lines/dots, no role text).
            let connector: AnyElement = if is_root {
                div().w(px(8.)).h(px(1.)).flex_shrink_0().bg(grid_col).into_any_element()
            } else {
                div()
                    .w(px(12.))
                    .h_full()
                    .flex_shrink_0()
                    .relative()
                    .child(
                        div()
                            .absolute()
                            .left(px(5.))
                            .top(px(0.))
                            .w(px(1.))
                            .h_full()
                            .bg(grid_col),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(5.))
                            .top(px(LANE_H * 0.5))
                            .w(px(7.))
                            .h(px(1.))
                            .bg(grid_col),
                    )
                    .into_any_element()
            };

            let label_col = div()
                .id(label_id)
                .w(px(label_w))
                .h(px(LANE_H))
                .flex_shrink_0()
                .min_w_0()
                .pl(px(4. + indent * 0.5))
                .pr(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .rounded(px(4.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_click(move |_ev, _w, cx: &mut gpui_kit::App| {
                    push_action(WaterfallAction::FocusAgent(agent_idx));
                    cx.refresh_windows();
                })
                .tooltip(tip(tip_text))
                .child(connector)
                .child(
                    div()
                        .w(px(12.))
                        .h(px(12.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(6.))
                                .h(px(6.))
                                .rounded_full()
                                .bg(dot_col),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(name_col)
                        .child(SharedString::from(lane_name)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.))
                        .font_family(MONO_FONT)
                        .text_color(ctx_col)
                        .child(SharedString::from(
                            if lane.context_label.is_empty() {
                                "--%".to_string()
                            } else {
                                lane.context_label.clone()
                            },
                        )),
                );

            // Right track: relative container with fractional grid lines and span bars.
            let mut track = div()
                .id(track_id)
                .relative()
                .flex_1()
                .h(px(LANE_H))
                .min_w_0()
                .overflow_hidden()
                .border_b_1()
                .border_color(alpha(border_subtle, 0.4));

            for i in 1..5 {
                let frac = i as f32 / 5.0;
                track = track.child(
                    div()
                        .absolute()
                        .left(relative(frac))
                        .top(px(0.))
                        .w(px(1.))
                        .h(px(LANE_H))
                        .bg(grid_col),
                );
            }

            if lane.spans.is_empty() {
                // Clean empty track: only a faint baseline spanning the full track width.
                track = track.child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .right(px(0.))
                        .top(px(LANE_H * 0.5))
                        .h(px(1.))
                        .bg(alpha(border_subtle, 0.35)),
                );
            } else {
                for (s_idx, span) in lane.spans.iter().enumerate() {
                    if span.duration_ms <= 0 && !span.is_live {
                        continue;
                    }
                    // Clamp span into visible window while keeping minimum visibility.
                    let raw_left = span.start_ms.max(0) as f32 / win_ms as f32;
                    let raw_w = span.duration_ms.max(1) as f32 / win_ms as f32;
                    if raw_left >= 1.0 {
                        continue;
                    }
                    let frac_left = raw_left.clamp(0.0, 0.985);
                    let frac_w = raw_w.clamp(0.0, 1.0 - frac_left);
                    let approx_bar_w = frac_w * est_track_w;

                    let kind = span.kind.as_str();
                    let base_col = if span.is_error {
                        err_col
                    } else {
                        match kind {
                            "python" => python_col,
                            "tool" => tool_col,
                            "message" => msg_col,
                            "wait" => faint,
                            _ => accent,
                        }
                    };

                    let is_message = kind == "message";
                    let is_wait = kind == "wait";

                    let (bar_bg, bar_border, text_col) = if span.is_error {
                        (alpha(err_col, 0.22), alpha(err_col, 0.85), p.c(&p.error))
                    } else if is_message {
                        (alpha(msg_col, 0.16), alpha(msg_col, 0.45), muted)
                    } else if is_wait {
                        (alpha(faint, 0.08), alpha(faint, 0.32), faint)
                    } else {
                        (alpha(base_col, 0.20), alpha(base_col, 0.80), p.c(&p.text_primary))
                    };

                    let bar_h = if is_message { 6.0 } else if is_wait { 14.0 } else { 22.0 };
                    let bar_top = (LANE_H - bar_h) * 0.5;

                    let span_id = span.span_id.clone();
                    let span_label = if span.label.is_empty() {
                        format!("{} ({})", span.kind, span.span_id)
                    } else {
                        span.label.clone()
                    };
                    let tip_label = format!(
                        "{}\nkind: {}  duration: {}  start: +{}\nspan_id: {}{}",
                        span_label,
                        span.kind,
                        format_duration_ms(span.duration_ms),
                        format_duration_ms(span.start_ms),
                        span.span_id,
                        if span.is_live { "\nstatus: running" } else if span.is_error { "\nstatus: error" } else { "" },
                    );

                    let show_text = approx_bar_w >= MIN_SPAN_LABEL_W && !is_message;
                    let is_wait_dashed = is_wait && !span.is_error;

                    let mut bar = div()
                        .id(SharedString::from(format!(
                            "awf-span-{}-{}-{}-{}",
                            sid_safe, lane.agent_idx, lane_pos, s_idx
                        )))
                        .absolute()
                        .left(relative(frac_left))
                        .top(px(bar_top))
                        .w(relative(frac_w))
                        .min_w(px(3.))
                        .h(px(bar_h))
                        .flex()
                        .flex_row()
                        .items_center()
                        .rounded(px(3.))
                        .bg(bar_bg)
                        .border_1()
                        .border_color(bar_border)
                        .overflow_hidden()
                        .cursor_pointer()
                        .hover(move |s| s.bg(alpha(base_col, 0.34)))
                        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                        .on_click(move |_ev, _w, cx: &mut gpui_kit::App| {
                            push_action(WaterfallAction::InspectSpan {
                                agent_idx,
                                span_id: span_id.clone(),
                            });
                            cx.refresh_windows();
                        })
                        .tooltip(tip(tip_label));

                    if is_wait_dashed {
                        bar = bar.border_dashed();
                    }

                    if show_text {
                        bar = bar.child(
                            div()
                                .px(px(5.))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(text_col)
                                .child(SharedString::from(span_label)),
                        );
                    }

                    // Live spans draw a breathing dot at the right end of the bar.
                    if span.is_live {
                        let live_col = if span.is_error { err_col } else { base_col };
                        bar = bar.child(
                            div()
                                .ml_auto()
                                .mr(px(if show_text { 4. } else { 0. }))
                                .w(px(5.))
                                .h(px(5.))
                                .rounded_full()
                                .flex_shrink_0()
                                .bg(live_col)
                                .with_animation(
                                    SharedString::from(format!(
                                        "awf-live-{}-{}-{}-{}",
                                        sid_safe, lane.agent_idx, lane_pos, s_idx
                                    )),
                                    Animation::new(Duration::from_millis(1400))
                                        .repeat()
                                        .with_easing(ease_in_out),
                                    |this, delta| {
                                        let wave = (delta * std::f32::consts::TAU).cos() * -0.5 + 0.5;
                                        this.opacity(0.30 + 0.70 * wave)
                                    },
                                ),
                        );
                    }

                    track = track.child(bar);
                }
            }

            body = body.child(
                div()
                    .id(row_id)
                    .flex_shrink_0()
                    .w_full()
                    .h(px(LANE_H))
                    .flex()
                    .flex_row()
                    .items_center()
                    .relative()
                    .child(label_col)
                    .child(track),
            );
        }

        // Current-time cursor line across the lane column (always shown for clean empty
        // lanes at startup, and while agents are streaming or spans are live).
        let total_spans: usize = lanes.iter().map(|l| l.spans.len()).sum();
        let any_live = lanes.iter().any(|l| l.is_streaming || l.spans.iter().any(|s| s.is_live));
        if total_spans == 0 || any_live {
            body = body.child(
                div()
                    .absolute()
                    .right(px(TAIL_OFFSET_PX))
                    .top(px(0.))
                    .w(px(1.))
                    .h(px(LANE_H * lanes.len() as f32))
                    .bg(alpha(accent, 0.65)),
            );
        }
    }

    let legend = div()
        .id("awf-legend")
        .flex_shrink_0()
        .w_full()
        .pt(px(7.))
        .mt(px(2.))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap_x(px(12.))
        .gap_y(px(4.))
        .child(legend_item("model", accent, p.c(&p.text_muted)))
        .child(legend_item("python", python_col, p.c(&p.text_muted)))
        .child(legend_item("tool", tool_col, p.c(&p.text_muted)))
        .child(legend_item("error", err_col, p.c(&p.text_muted)));

    let width_probe = canvas(
        move |bounds: Bounds<Pixels>, window, _cx| {
            let w = f32::from(bounds.size.width);
            if w.is_finite() && w > 20.0 {
                let prev = WATERFALL_MEASURED_W.with(|c| c.get());
                if (prev - w).abs() > 4.0 {
                    WATERFALL_MEASURED_W.with(|c| c.set(w));
                    window.on_next_frame(|w, _cx| w.refresh());
                }
            }
        },
        |_b, _p, _w, _cx| {},
    )
    .absolute()
    .inset_0()
    .w_full()
    .h_full();

    div()
        .id("activity-waterfall-root")
        .relative()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .p(px(8.))
        .rounded(px(6.))
        .bg(alpha(p.c(&p.bg_card), 0.92))
        .border_1()
        .border_color(alpha(border_subtle, 0.8))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .child(width_probe)
        .child(ruler_row)
        .child(body)
        .child(legend)
        .into_any_element()
}

fn empty_cursor_line(height: f32, accent: Hsla) -> gpui_kit::Div {
    div()
        .absolute()
        .right(px(TAIL_OFFSET_PX))
        .top(px(0.))
        .w(px(1.))
        .h(px(height))
        .bg(alpha(accent, 0.7))
}

fn legend_item(label: &str, dot: Hsla, text_col: Hsla) -> gpui_kit::Div {
    div()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .child(
            div()
                .w(px(6.))
                .h(px(6.))
                .rounded_full()
                .bg(dot),
        )
        .child(
            div()
                .text_size(px(10.))
                .font_family(MONO_FONT)
                .text_color(text_col)
                .child(label.to_string()),
        )
}
