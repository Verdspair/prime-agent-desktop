//! Context usage detail popover (opened from the composer context percentage capsule).
//!
//! Two distinct concepts are kept strictly separate:
//! - Context window occupancy (`context_tokens` / `context_window` / `context_percent`)
//!   from `contextUsage`. After compaction `tokens` and `percent` can be null before the
//!   next LLM response; that state renders `--%` with a dashed track and never fakes `0%`.
//! - Session billing totals (`input_tokens`, `output_tokens`, `cache_*`, `total_cost_usd`)
//!   from `get_session_stats` `tokens` and `cost`, plus message counters. These are
//!   cumulative session totals, never drawn as window occupancy bars.

use std::cell::RefCell;
use std::collections::VecDeque;

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    div, prelude::*, px, AnyElement, App, Context, FontWeight, Hsla, KeyDownEvent, MouseButton,
    SharedString,
};
use serde_json::Value;

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";

#[derive(Clone, Debug, Default)]
pub struct ContextCardData {
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub context_percent: Option<f32>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub total_cost_usd: Option<f64>,
    pub user_messages: Option<u64>,
    pub assistant_messages: Option<u64>,
    pub tool_calls: Option<u64>,
    pub total_messages: Option<u64>,
    pub model_name: String,
    pub is_compacting: bool,
    pub is_streaming: bool,
    pub session_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextCardAction {
    ToggleOpen,
    Compact,
    OpenSessionTree,
    ExportHtml,
    Close,
}

thread_local! {
    static CONTEXT_CARD_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CONTEXT_CARD_QUEUE: RefCell<VecDeque<ContextCardAction>> = const { RefCell::new(VecDeque::new()) };
    /// Window-coordinate bounds of the composer `3%` capsule, captured in prepaint.
    static CTX_PILL_BOUNDS: RefCell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>> = const { RefCell::new(None) };
    static CONTEXT_CARD_FH: RefCell<Option<gpui_kit::FocusHandle>> = const { RefCell::new(None) };
}

pub fn set_ctx_pill_bounds(bounds: Option<gpui_kit::Bounds<gpui_kit::Pixels>>) {
    CTX_PILL_BOUNDS.with(|b| *b.borrow_mut() = bounds);
}

pub fn ctx_pill_bounds() -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
    CTX_PILL_BOUNDS.with(|b| *b.borrow())
}

pub fn context_card_is_open() -> bool {
    CONTEXT_CARD_OPEN.with(|open| open.get())
}

pub fn set_context_card_open(open: bool) {
    CONTEXT_CARD_OPEN.with(|cell| cell.set(open));
}

pub fn push_context_card_action(action: ContextCardAction) {
    CONTEXT_CARD_QUEUE.with(|q| q.borrow_mut().push_back(action));
}

pub fn take_context_card_action() -> Option<ContextCardAction> {
    CONTEXT_CARD_QUEUE.with(|q| q.borrow_mut().pop_front())
}

fn number_u64_at(root: &Value, ptr: &str) -> Option<u64> {
    let v = root.pointer(ptr)?;
    if v.is_null() {
        return None;
    }
    v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
}

fn number_f64_at(root: &Value, ptr: &str) -> Option<f64> {
    let v = root.pointer(ptr)?;
    v.as_f64().filter(|f| f.is_finite())
}

fn non_empty_str_at<'a>(root: &'a Value, ptr: &str) -> Option<&'a str> {
    root.pointer(ptr)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Build `ContextCardData` from a `session.stats` (or `get_session_stats`) JSON payload.
///
/// Accepts both the bridge `session.stats` shape (flat `contextTokens` / `contextPercent`
/// plus nested `contextUsage` and cumulative `tokens` / `cost`) and a raw daemon
/// `get_session_stats` result or a `{ stats: ... }` wrapper.
pub fn context_card_data_from_stats(
    stats_json: &Value,
    session_name: &str,
    model_name: &str,
    is_streaming: bool,
) -> ContextCardData {
    let inner = if stats_json.get("tokens").is_some()
        || stats_json.get("contextUsage").is_some()
        || stats_json.get("contextTokens").is_some()
        || stats_json.get("contextPercent").is_some()
    {
        stats_json
    } else if let Some(nested) = stats_json.get("stats").filter(|v| v.is_object()) {
        nested
    } else {
        stats_json
    };

    let context_percent = number_f64_at(inner, "/contextPercent")
        .or_else(|| number_f64_at(inner, "/contextUsage/percent"))
        .map(|v| v as f32);

    let context_tokens = number_u64_at(inner, "/contextTokens")
        .or_else(|| number_u64_at(inner, "/contextUsage/tokens"));

    let context_window = number_u64_at(inner, "/contextWindow")
        .or_else(|| number_u64_at(inner, "/contextUsage/contextWindow"))
        .filter(|w| *w > 0);

    // Only draw a percentage bar when we know the occupancy is real.
    // If tokens is explicitly null after compaction, contextUsage.percent is null too.
    let context_percent = match (context_percent.filter(|p| p.is_finite()), context_tokens) {
        (Some(p), _) => Some(p.clamp(0.0, 100.0)),
        (None, Some(used)) => context_window.and_then(|w| {
            let pct = ((used as f64 / w as f64) * 100.0) as f32;
            pct.is_finite().then(|| pct.clamp(0.0, 100.0))
        }),
        (None, None) => None,
    };

    let tokens_root = if inner.pointer("/tokens").map(|t| t.is_object()).unwrap_or(false) {
        inner
    } else if inner.pointer("/tokens/tokens").map(|t| t.is_object()).unwrap_or(false) {
        inner.pointer("/tokens").unwrap_or(inner)
    } else {
        inner
    };

    let input_tokens = number_u64_at(tokens_root, "/tokens/input");
    let output_tokens = number_u64_at(tokens_root, "/tokens/output");
    let cache_read_tokens = number_u64_at(tokens_root, "/tokens/cacheRead");
    let cache_write_tokens = number_u64_at(tokens_root, "/tokens/cacheWrite");

    let total_cost_usd = number_f64_at(inner, "/cost");

    let user_messages = number_u64_at(inner, "/userMessages");
    let assistant_messages = number_u64_at(inner, "/assistantMessages");
    let tool_calls = number_u64_at(inner, "/toolCalls");
    let total_messages = number_u64_at(inner, "/totalMessages");

    let resolved_session_name = non_empty_str_at(inner, "/sessionName")
        .or_else(|| non_empty_str_at(inner, "/name"))
        .unwrap_or(session_name.trim())
        .to_string();

    let resolved_model = non_empty_str_at(inner, "/model")
        .or_else(|| non_empty_str_at(inner, "/model/name"))
        .or_else(|| non_empty_str_at(inner, "/model/id"))
        .unwrap_or(model_name.trim())
        .to_string();

    let resolved_streaming = inner
        .get("isStreaming")
        .and_then(Value::as_bool)
        .unwrap_or(is_streaming);

    ContextCardData {
        context_tokens,
        context_window,
        context_percent,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_cost_usd,
        user_messages,
        assistant_messages,
        tool_calls,
        total_messages,
        model_name: resolved_model,
        is_compacting: inner.get("isCompacting").and_then(Value::as_bool).unwrap_or(false),
        is_streaming: resolved_streaming,
        session_name: resolved_session_name,
    }
}

fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        let v = n as f64 / 1_000_000.0;
        if v >= 100.0 {
            format!("{:.0}M", v)
        } else if v >= 10.0 {
            format!("{:.1}M", v)
        } else {
            format!("{:.2}M", v)
        }
    } else if n >= 1_000 {
        let v = n as f64 / 1_000.0;
        if v >= 100.0 {
            format!("{:.0}k", v)
        } else {
            format!("{:.1}k", v)
        }
    } else {
        n.to_string()
    }
}

fn tokens_or_dash(n: Option<u64>) -> String {
    n.map(format_compact_tokens).unwrap_or_else(|| "--".to_string())
}

fn format_cost(c: Option<f64>) -> String {
    match c {
        Some(v) if v.is_finite() && v > 0.0 && v < 0.0001 => "<$0.0001".to_string(),
        Some(v) if v.is_finite() && v >= 0.0 => format!("${:.4}", v),
        _ => "--".to_string(),
    }
}

fn format_percent(pct: Option<f32>) -> String {
    match pct {
        Some(v) if v.is_finite() => {
            let rounded_tenth = (v * 10.0).round() / 10.0;
            if rounded_tenth.fract().abs() < 0.05 {
                format!("{:.0}%", rounded_tenth)
            } else {
                format!("{:.1}%", rounded_tenth)
            }
        }
        _ => "--%".to_string(),
    }
}

fn tip(label: String) -> impl Fn(&mut gpui_kit::Window, &mut App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

fn with_alpha(mut c: Hsla, a: f32) -> Hsla {
    c.a = a;
    c
}

/// A single compact aligned row: icon + label on the left, monospace value right-aligned.
fn usage_row(
    icon_name: &str,
    label: &str,
    value: String,
    icon_color: Hsla,
    text_muted: Hsla,
    text_primary: Hsla,
    text_faint: Hsla,
) -> gpui_kit::Div {
    let is_missing = value == "--";
    div()
        .w_full()
        .h(px(22.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .min_w_0()
                .child(icon(icon_name, 11.5, icon_color))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(text_muted)
                        .whitespace_nowrap()
                        .child(label.to_string()),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .text_color(if is_missing { text_faint } else { text_primary })
                .whitespace_nowrap()
                .child(value),
        )
}

fn action_button(
    id: &'static str,
    icon_name: &'static str,
    label: &'static str,
    tooltip_text: &'static str,
    icon_override: Option<Hsla>,
    hover_bg: Hsla,
    hover_border: Hsla,
    hover_fg: Hsla,
    border: Hsla,
    bg: Hsla,
    fg: Hsla,
    icon_col: Hsla,
    action: ContextCardAction,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let icon_col = icon_override.unwrap_or(icon_col);
    div()
        .id(SharedString::from(id))
        .debug_selector(move || id.to_string())
        .flex_1()
        .min_w_0()
        .h(px(28.))
        .rounded(px(5.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .hover(move |s| s.bg(hover_bg).border_color(hover_border).text_color(hover_fg))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            push_context_card_action(action.clone());
            set_context_card_open(false);
            cx.refresh_windows();
        })
        .tooltip(tip(tooltip_text.to_string()))
        .child(icon(icon_name, 11.5, icon_col))
        .child(
            div()
                .text_size(px(11.))
                .text_color(fg)
                .whitespace_nowrap()
                .child(label),
        )
}

pub fn render_context_card(
    data: &ContextCardData,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let card_bg = p.c(&p.bg_elevated);
    let border_strong = p.c(&p.border_strong);
    let border_subtle = p.c(&p.border_subtle);
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let text_faint = p.c(&p.text_faint);
    let accent = p.c(&p.accent);
    let bg_base = p.c(&p.bg_base);
    let bg_hover = p.c(&p.bg_hover);

    let pct_val = data.context_percent.filter(|v| v.is_finite());
    let pct_label = format_percent(pct_val);
    let is_warn = pct_val.map(|v| v >= 80.0).unwrap_or(false);
    let is_critical = pct_val.map(|v| v >= 95.0).unwrap_or(false);
    let pct_color = if is_critical {
        p.c(&p.error)
    } else if is_warn {
        p.c(&p.warning)
    } else if pct_val.is_none() {
        text_faint
    } else {
        accent
    };

    let token_subtitle = match (data.context_tokens, data.context_window) {
        (Some(used), Some(win)) => {
            format!("{} / {} tokens", format_compact_tokens(used), format_compact_tokens(win))
        }
        (None, Some(win)) => format!("-- / {} tokens", format_compact_tokens(win)),
        (Some(used), None) => format!("{} tokens", format_compact_tokens(used)),
        (None, None) => "-- tokens".to_string(),
    };

    // Main occupancy bar: single solid fill of context_percent, never session billing tokens.
    // Use exact ratio when both tokens and window are known so 3% never draws a fake 0.5px sliver.
    let fill_ratio = match (data.context_tokens, data.context_window.filter(|w| *w > 0), pct_val) {
        (Some(used), Some(win), _) => (used as f32 / win as f32).clamp(0.0, 1.0),
        (_, _, Some(pct)) => (pct / 100.0).clamp(0.0, 1.0),
        _ => 0.0,
    };
    let fill_color = if is_critical {
        p.c(&p.error)
    } else if is_warn {
        p.c(&p.warning)
    } else {
        accent
    };

    let bar_fill = if pct_val.is_none() && data.context_tokens.is_none() {
        // Dashed unknown track after compaction, never drawn as 0%.
        div()
            .w_full()
            .h(px(6.))
            .rounded(px(3.))
            .border_1()
            .border_color(border_strong)
            .border_dashed()
            .bg(bg_base)
            .into_any_element()
    } else {
        div()
            .w_full()
            .h(px(6.))
            .rounded(px(3.))
            .bg(bg_base)
            .border_1()
            .border_color(border_subtle)
            .overflow_hidden()
            .flex()
            .flex_row()
            .child(
                div()
                    .h_full()
                    .w(gpui_kit::relative(fill_ratio.max(0.005).min(1.0)))
                    .rounded(px(2.))
                    .bg(fill_color),
            )
            .into_any_element()
    };

    let status_dot_col = if data.is_compacting {
        p.c(&p.warning)
    } else if data.is_streaming {
        accent
    } else {
        text_faint
    };
    let status_tip = if data.is_compacting {
        "Compacting context"
    } else if data.is_streaming {
        "Streaming"
    } else {
        "Idle"
    };

    let close_btn = div()
        .id("ctx-card-close")
        .debug_selector(|| "ctx-card-close".to_string())
        .w(px(22.))
        .h(px(22.))
        .flex_shrink_0()
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|_this, _, _, cx| {
            cx.stop_propagation();
            set_context_card_open(false);
            push_context_card_action(ContextCardAction::Close);
            cx.refresh_windows();
        }))
        .tooltip(tip("Close".to_string()))
        .child(icon("x", 11., text_muted));

    // Compact session metadata line (no "SessionUnnamed" label collision).
    let mut subtitle_right = div()
        .id("ctx-card-status-wrap")
        .debug_selector(|| "ctx-card-status-wrap".to_string())
        .min_w_0()
        .flex_shrink(1.)
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .w(px(5.))
                .h(px(5.))
                .flex_shrink_0()
                .rounded_full()
                .bg(status_dot_col),
        )
        .tooltip(tip(status_tip.to_string()));

    if !data.session_name.trim().is_empty() {
        subtitle_right = subtitle_right.child(
            div()
                .min_w_0()
                .flex_shrink(1.)
                .text_size(px(10.5))
                .text_color(text_muted)
                .whitespace_nowrap()
                .truncate()
                .child(data.session_name.clone()),
        );
    }
    if !data.model_name.trim().is_empty() {
        subtitle_right = subtitle_right.child(
            div()
                .min_w_0()
                .flex_shrink(1.)
                .font_family(MONO_FONT)
                .text_size(px(10.))
                .text_color(text_faint)
                .whitespace_nowrap()
                .truncate()
                .child(data.model_name.clone()),
        );
    }

    let mut usage_rows = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(usage_row(
            "arrow-right",
            "Input",
            tokens_or_dash(data.input_tokens),
            text_muted,
            text_muted,
            text_primary,
            text_faint,
        ))
        .child(usage_row(
            "send",
            "Output",
            tokens_or_dash(data.output_tokens),
            text_muted,
            text_muted,
            text_primary,
            text_faint,
        ));

    if data.cache_read_tokens.is_some() || data.cache_write_tokens.is_some() {
        usage_rows = usage_rows
            .child(usage_row(
                "layers",
                "Cache read",
                tokens_or_dash(data.cache_read_tokens),
                text_muted,
                text_muted,
                text_primary,
                text_faint,
            ))
            .child(usage_row(
                "copy",
                "Cache write",
                tokens_or_dash(data.cache_write_tokens),
                text_muted,
                text_muted,
                text_primary,
                text_faint,
            ));
    }

    usage_rows = usage_rows.child(
        div()
            .w_full()
            .pt(px(3.))
            .mt(px(1.))
            .border_t_1()
            .border_color(with_alpha(border_subtle, 0.8))
            .child(usage_row(
                "dollar",
                "Cost",
                format_cost(data.total_cost_usd),
                text_muted,
                text_muted,
                text_primary,
                text_faint,
            )),
    );

    // Bottom session message/tool summary line, only when backend provides counters.
    let mut footer_stats: Option<String> = None;
    match (data.total_messages, data.tool_calls) {
        (Some(m), Some(t)) => footer_stats = Some(format!("{} messages, {} tool calls", m, t)),
        (Some(m), None) => footer_stats = Some(format!("{} messages", m)),
        (None, Some(t)) => footer_stats = Some(format!("{} tool calls", t)),
        (None, None) => {}
    }

    let actions = div()
        .w_full()
        .pt(px(2.))
        .flex()
        .flex_row()
        .gap(px(6.))
        .child(action_button(
            "ctx-card-compact",
            "compress",
            "Compact",
            if data.is_compacting { "Compaction in progress" } else { "Compact context" },
            if data.is_compacting { Some(p.c(&p.warning)) } else { None },
            bg_hover,
            border_strong,
            text_primary,
            border_subtle,
            bg_base,
            text_primary,
            text_muted,
            ContextCardAction::Compact,
        ))
        .child(action_button(
            "ctx-card-tree",
            "git-fork",
            "Tree",
            "Open session tree",
            None,
            bg_hover,
            border_strong,
            text_primary,
            border_subtle,
            bg_base,
            text_primary,
            text_muted,
            ContextCardAction::OpenSessionTree,
        ))
        .child(action_button(
            "ctx-card-export",
            "download",
            "Export",
            "Export session HTML",
            None,
            bg_hover,
            border_strong,
            text_primary,
            border_subtle,
            bg_base,
            text_primary,
            text_muted,
            ContextCardAction::ExportHtml,
        ));

    let card_fh = CONTEXT_CARD_FH.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    });

    let mut card = div()
        .id("context-card-root")
        .debug_selector(|| "context-card-root".to_string())
        .w(px(340.))
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(8.))
        .px(px(14.))
        .py(px(11.))
        .rounded(px(8.))
        .bg(card_bg)
        .border_1()
        .border_color(border_strong)
        .shadow_lg()
        .occlude()
        .track_focus(&card_fh)
        .on_action::<crate::EscapeGlobal>(cx.listener(|_this, _ev: &crate::EscapeGlobal, _w, cx| {
            context_card_set_closed_and_push();
            cx.stop_propagation();
            cx.refresh_windows();
        }))
        .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, _w, cx| {
            if ev.keystroke.key.as_str() == "escape" {
                context_card_set_closed_and_push();
                cx.stop_propagation();
                cx.refresh_windows();
            }
        }))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_scroll(|_, _, cx| cx.stop_propagation())
        // Header row: small "Context" label + exact percent + close x
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .gap(px(8.))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(text_muted)
                                .whitespace_nowrap()
                                .child("Context"),
                        )
                        .child(
                            div()
                                .font_family(MONO_FONT)
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(pct_color)
                                .whitespace_nowrap()
                                .child(pct_label),
                        ),
                )
                .child(close_btn),
        )
        // Occupancy bar and token fraction
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(bar_fill)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .debug_selector(|| "ctx-card-token-subtitle".to_string())
                                .font_family(MONO_FONT)
                                .text_size(px(10.5))
                                .text_color(text_muted)
                                .whitespace_nowrap()
                                .truncate()
                                .min_w_0()
                                .flex_shrink(1.)
                                .child(token_subtitle),
                        )
                        .child(subtitle_right),
                ),
        )
        // Divider
        .child(
            div()
                .w_full()
                .h(px(1.))
                .bg(with_alpha(border_subtle, 0.85)),
        )
        // Session usage section (explicitly cumulative billing totals, not window share)
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(10.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(text_muted)
                                .whitespace_nowrap()
                                .child("Session usage"),
                        )
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(with_alpha(text_muted, 0.85))
                                .whitespace_nowrap()
                                .child("cumulative"),
                        ),
                )
                .child(usage_rows),
        );

    if let Some(fs) = footer_stats {
        card = card.child(
            div()
                .w_full()
                .text_size(px(10.))
                .font_family(MONO_FONT)
                .text_color(text_muted)
                .whitespace_nowrap()
                .truncate()
                .child(fs),
        );
    }

    card.child(actions).into_any_element()
}

/// Anchor position for the Context card bottom-left corner given an optional measured pill rect.
/// With `Anchor::BottomLeft`, the card bottom sits 6px above the pill top and its left edge aligns
/// with the pill left edge. Without a measured pill, fall back near the bottom-left of the viewport.
pub fn context_card_anchor_point(
    pill: Option<gpui_kit::Bounds<gpui_kit::Pixels>>,
    viewport_h: gpui_kit::Pixels,
) -> gpui_kit::Point<gpui_kit::Pixels> {
    let valid_pill = pill.filter(|b| {
        let ox = f32::from(b.origin.x);
        let oy = f32::from(b.origin.y);
        let bw = f32::from(b.size.width);
        let bh = f32::from(b.size.height);
        ox.is_finite() && oy.is_finite() && bw.is_finite() && bh.is_finite() && bw > 0.0 && bh > 0.0
    });
    match valid_pill {
        Some(b) => gpui_kit::point(b.origin.x.max(px(6.)), (b.origin.y - px(6.)).max(px(6.))),
        None => {
            let vh = f32::from(viewport_h);
            let fallback_y = if vh.is_finite() { (vh - 360.0).max(6.0) } else { 6.0 };
            gpui_kit::point(px(48.), px(fallback_y))
        }
    }
}

fn context_card_set_closed_and_push() {
    set_context_card_open(false);
    push_context_card_action(ContextCardAction::Close);
}

#[cfg(test)]
#[path = "context_card_anchor_tests.rs"]
mod context_card_anchor_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_bridge_session_stats_json() {
        let v = json!({
            "sessionId": "abc",
            "userMessages": 2,
            "assistantMessages": 11,
            "toolCalls": 9,
            "totalMessages": 24,
            "tokens": { "input": 11965, "output": 2019, "cacheRead": 108416, "cacheWrite": 0, "total": 122400 },
            "cost": 0.0033313979999999997,
            "contextUsage": { "tokens": 13090, "contextWindow": 400000, "percent": 3.2725 },
            "contextTokens": 13090,
            "contextWindow": 400000,
            "contextPercent": 3.2725,
            "model": "kanglives/qoder-DeepSeek-Flash",
            "sessionName": null
        });
        let d = context_card_data_from_stats(&v, "My session", "fallback", false);
        assert_eq!(d.context_tokens, Some(13090));
        assert_eq!(d.context_window, Some(400000));
        assert!((d.context_percent.unwrap() - 3.2725).abs() < 1e-3);
        assert_eq!(d.input_tokens, Some(11965));
        assert_eq!(d.output_tokens, Some(2019));
        assert_eq!(d.cache_read_tokens, Some(108416));
        assert_eq!(d.cache_write_tokens, Some(0));
        assert!(d.total_cost_usd.unwrap() > 0.0033);
        assert_eq!(d.total_messages, Some(24));
        assert_eq!(d.tool_calls, Some(9));
        assert_eq!(d.session_name, "My session");
        assert_eq!(d.model_name, "kanglives/qoder-DeepSeek-Flash");
    }

    #[test]
    fn handles_compaction_null_tokens_and_f32_percent() {
        let v = json!({
            "contextUsage": { "tokens": null, "contextWindow": 400000, "percent": null },
            "contextTokens": null,
            "contextPercent": null,
            "tokens": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 },
            "cost": 0
        });
        let d = context_card_data_from_stats(&v, "Unnamed session", "m", true);
        assert_eq!(d.context_tokens, None);
        assert_eq!(d.context_percent, None);
        assert_eq!(d.context_window, Some(400000));
        assert_eq!(d.input_tokens, Some(0));
        assert_eq!(d.total_cost_usd, Some(0.0));
        assert!(d.is_streaming);
    }

    #[test]
    fn computes_percent_from_tokens_when_percent_null() {
        let v = json!({
            "contextUsage": { "tokens": 12000, "contextWindow": 400000, "percent": null },
            "tokens": { "input": 10, "output": 20, "cacheRead": 30, "cacheWrite": 40 }
        });
        let d = context_card_data_from_stats(&v, "", "", false);
        assert!((d.context_percent.unwrap() - 3.0).abs() < 1e-4);
    }

    #[test]
    fn context_card_clamps_overbudget_percent_and_guards_negative_cost_and_anchor() {
        let v = json!({
            "contextUsage": { "tokens": 500000, "contextWindow": 400000, "percent": null },
            "cost": -1.25
        });
        let d = context_card_data_from_stats(&v, "", "", false);
        assert_eq!(d.context_percent, Some(100.0));
        assert_eq!(format_cost(d.total_cost_usd), "--");

        let offscreen = gpui_kit::Bounds::new(gpui_kit::point(px(-20.), px(2.)), gpui_kit::size(px(40.), px(16.)));
        let pt = context_card_anchor_point(Some(offscreen), px(800.));
        assert_eq!(f32::from(pt.x), 6.0);
        assert_eq!(f32::from(pt.y), 6.0);

        let nan_pill = gpui_kit::Bounds::new(gpui_kit::point(px(f32::NAN), px(100.)), gpui_kit::size(px(40.), px(16.)));
        let fb = context_card_anchor_point(Some(nan_pill), px(f32::NAN));
        assert_eq!(f32::from(fb.x), 48.0);
        assert_eq!(f32::from(fb.y), 6.0);
    }
}





