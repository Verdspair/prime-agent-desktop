//! Declarative dynamic UI renderer (for extension `setWidget` content and MCP/extension
//! custom cards) and Extension UI dialog cards (`select` / `confirm` / `input` / `editor`).
//!
//! Research alignment (Prime Agent v0.9.8 TS source + wiring reports):
//! - `ExtensionUIContext` methods in `core/extensions/types.ts`:
//!   `select`, `confirm`, `input`, `editor`, `notify`, `setStatus`, `setWidget`, etc.
//! - Only four daemon methods expect a response (`isDaemonDialogExtensionUiRequest` in
//!   `daemon-protocol.ts`): `select` | `confirm` | `input` | `editor`.
//! - Official response union (`DaemonExtensionUIResponse`):
//!   `{ value: string } | { confirmed: boolean } | { cancelled: true }`.
//!   `ExtensionUiReply` mirrors this 1:1 and the main app sends it via
//!   `AgentConnection.respondToExtensionUiRequest(request_id, response)` (never
//!   leaving an extension promise hanging; cancel buttons emit `cancelled: Some(true)`).
//! - Non-dialog `setWidget` wire payload in daemon mode is
//!   `{ widgetKey, widgetLines: string[] | undefined, widgetPlacement }`.
//!   `widgetLines` often contains plain text or markdown strings; `render_dynamic_node`
//!   accepts either a single node object, an array of nodes, or a plain string. It also
//!   recognizes `{ "type": "setWidget", "widgetKey": "...", "widgetLines": [...] }` or
//!   `{ "type": "widget", ... }` envelopes so the bridge can pass payloads straight through.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;

use gpui_kit::component::input::{
    Input, InputEvent, InputState, Textarea, TextareaState,
};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    div, img, prelude::*, px, AnyElement, Context, Entity, FontWeight, HighlightStyle, Hsla,
    MouseButton, ObjectFit, SharedString, StyledText,
};
use serde_json::{json, Value};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";

#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionUiReply {
    pub request_id: String,
    pub value: Option<String>,
    pub confirmed: Option<bool>,
    pub cancelled: Option<bool>,
}

thread_local! {
    static DYNAMIC_UI_EVENTS: RefCell<Vec<(String, Value)>> = const { RefCell::new(Vec::new()) };
    static EXTENSION_UI_REPLIES: RefCell<Vec<ExtensionUiReply>> = const { RefCell::new(Vec::new()) };
    static EXT_INPUTS: RefCell<HashMap<String, Entity<InputState>>> = RefCell::new(HashMap::new());
    static EXT_EDITORS: RefCell<HashMap<String, Entity<TextareaState>>> = RefCell::new(HashMap::new());
}

pub fn take_dynamic_ui_events() -> Vec<(String, Value)> {
    DYNAMIC_UI_EVENTS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

pub fn take_extension_ui_responses() -> Vec<ExtensionUiReply> {
    EXTENSION_UI_REPLIES.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

fn push_dynamic_event(id: String, payload: Value) {
    DYNAMIC_UI_EVENTS.with(|q| q.borrow_mut().push((id, payload)));
}

fn push_reply(reply: ExtensionUiReply) {
    EXTENSION_UI_REPLIES.with(|q| q.borrow_mut().push(reply));
}

/// Emit `{ cancelled: true }` for `req_id` and drop cached input entities.
/// Call this on abort, timeout, or `session_replaced` so extensions never block.
pub fn cancel_extension_ui_request(req_id: &str) {
    clear_extension_inputs(req_id);
    push_reply(ExtensionUiReply {
        request_id: req_id.to_string(),
        value: None,
        confirmed: None,
        cancelled: Some(true),
    });
}

pub fn clear_extension_inputs(req_id: &str) {
    EXT_INPUTS.with(|m| m.borrow_mut().remove(req_id));
    EXT_EDITORS.with(|m| m.borrow_mut().remove(req_id));
}

/// Convert an `ExtensionUiReply` into the exact wire JSON expected by
/// `respondToExtensionUiRequest` / `DaemonExtensionUIResponse`.
pub fn extension_reply_wire_json(reply: &ExtensionUiReply) -> Value {
    if reply.cancelled.unwrap_or(false) {
        json!({ "cancelled": true })
    } else if let Some(confirmed) = reply.confirmed {
        json!({ "confirmed": confirmed })
    } else {
        json!({ "value": reply.value.clone().unwrap_or_default() })
    }
}

fn tip(label: String) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

// ---------------------------------------------------------------------------
// Inline markdown-ish bold + code inline highlighting (`**bold**` and `` `code` ``)
// ---------------------------------------------------------------------------

fn inline_styled_text(
    text: &str,
    base_color: Hsla,
    code_bg: Hsla,
) -> (String, Vec<(Range<usize>, HighlightStyle)>) {
    let mut clean = String::with_capacity(text.len());
    let mut spans: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < text.len() {
        // Bold: **...**
        if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'*' {
            if let Some(end_rel) = text[i + 2..].find("**") {
                let inner = &text[i + 2..i + 2 + end_rel];
                if !inner.is_empty() {
                    let start = clean.len();
                    clean.push_str(inner);
                    let end = clean.len();
                    spans.push((
                        start..end,
                        HighlightStyle {
                            font_weight: Some(FontWeight::BOLD),
                            color: Some(base_color),
                            ..Default::default()
                        },
                    ));
                    i += end_rel + 4;
                    continue;
                }
            }
        }
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(end_rel) = text[i + 1..].find('`') {
                let inner = &text[i + 1..i + 1 + end_rel];
                if !inner.is_empty() {
                    let start = clean.len();
                    clean.push_str(inner);
                    let end = clean.len();
                    spans.push((
                        start..end,
                        HighlightStyle {
                            color: Some(base_color),
                            background_color: Some(code_bg),
                            ..Default::default()
                        },
                    ));
                    i += end_rel + 2;
                    continue;
                }
            }
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        clean.push(ch);
        i += ch.len_utf8();
    }

    if spans.is_empty() {
        (clean, Vec::new())
    } else {
        (clean, spans)
    }
}

fn rich_text_div(
    text: &str,
    size: f32,
    color: Hsla,
    bold_all: bool,
    p: &ThemePalette,
) -> gpui_kit::Div {
    let line_h = (size * 1.5).round();
    let base = div()
        .w_full()
        .min_w_0()
        .text_size(px(size))
        .line_height(px(line_h))
        .text_color(color);
    if bold_all {
        return base.font_weight(FontWeight::SEMIBOLD).child(text.to_string());
    }
    let (clean, spans) = inline_styled_text(text, color, p.c(&p.code_bg));
    if spans.is_empty() {
        base.child(clean)
    } else {
        base.child(StyledText::new(clean).with_highlights(spans))
    }
}

// ---------------------------------------------------------------------------
// Node helpers
// ---------------------------------------------------------------------------

fn node_type(node: &Value) -> &str {
    node.get("type").and_then(|v| v.as_str()).unwrap_or("text")
}

fn node_gap(node: &Value, default_gap: f32) -> f32 {
    node.get("gap")
        .and_then(|v| v.as_f64())
        .map(|v| v.clamp(0.0, 48.0) as f32)
        .unwrap_or(default_gap)
}

fn node_string<'a>(node: &'a Value, key: &str, fallback: &'a str) -> &'a str {
    node.get(key).and_then(|v| v.as_str()).unwrap_or(fallback)
}

fn badge_color(color_name: &str, p: &ThemePalette) -> Hsla {
    match color_name {
        "accent" | "primary" | "info" => p.c(&p.accent),
        "success" | "ok" | "green" => p.c(&p.success),
        "warn" | "warning" | "yellow" => p.c(&p.warning),
        "error" | "danger" | "red" => p.c(&p.error),
        _ => p.c(&p.text_secondary),
    }
}

const MAX_DYNAMIC_UI_DEPTH: usize = 32;
const MAX_DYNAMIC_UI_CHILDREN: usize = 256;

fn clamp_spacer_height(node: &Value) -> f32 {
    node.get("height")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 240.0) as f32)
        .unwrap_or(8.0)
}

fn render_children(
    children: &Value,
    node_key: &str,
    depth: usize,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Vec<AnyElement> {
    if depth >= MAX_DYNAMIC_UI_DEPTH {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(arr) = children.as_array() {
        for (i, child) in arr.iter().take(MAX_DYNAMIC_UI_CHILDREN).enumerate() {
            let child_key = format!("{}-{}", node_key, i);
            out.push(render_dynamic_node_depth(child, &child_key, depth + 1, p, cx));
        }
    } else if !children.is_null() {
        out.push(render_dynamic_node_depth(children, node_key, depth + 1, p, cx));
    }
    out
}

fn render_text_lines(
    lines: &[Value],
    node_key: &str,
    depth: usize,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let mut col = div().w_full().flex().flex_col().gap(px(3.));
    if depth >= MAX_DYNAMIC_UI_DEPTH {
        return col.into_any_element();
    }
    for (i, line) in lines.iter().take(MAX_DYNAMIC_UI_CHILDREN).enumerate() {
        let line_val = if let Some(s) = line.as_str() {
            json!({ "type": "markdown", "text": s })
        } else {
            line.clone()
        };
        col = col.child(render_dynamic_node_depth(
            &line_val,
            &format!("{}-line{}", node_key, i),
            depth + 1,
            p,
            cx,
        ));
    }
    col.into_any_element()
}

pub fn render_dynamic_node(
    node: &Value,
    node_key: &str,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    render_dynamic_node_depth(node, node_key, 0, p, cx)
}

fn render_dynamic_node_depth(
    node: &Value,
    node_key: &str,
    depth: usize,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    if depth >= MAX_DYNAMIC_UI_DEPTH {
        return div().into_any_element();
    }
    // Plain string node -> markdown line (useful for `setWidget` string arrays).
    if let Some(s) = node.as_str() {
        return render_dynamic_node_depth(
            &json!({ "type": "markdown", "text": s }),
            node_key,
            depth + 1,
            p,
            cx,
        )
        .into_any_element();
    }
    // Array node -> vertical list of nodes (direct `widgetLines` pass-through).
    if let Some(arr) = node.as_array() {
        return render_text_lines(arr, node_key, depth, p, cx);
    }

    let kind = node_type(node);
    match kind {
        "card" => {
            let title = node_string(node, "title", "");
            let mut card = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(10.))
                .rounded(px(6.))
                .bg(p.c(&p.bg_card))
                .border_1()
                .border_color(p.c(&p.border_subtle));

            if !title.is_empty() {
                let card_icon = node_string(node, "icon", "layers");
                let title_text = title.to_string();
                card = card.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .pb(px(6.))
                        .border_b_1()
                        .border_color(p.c(&p.border_subtle))
                        .child(icon(card_icon, 13., p.c(&p.accent)))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.c(&p.text_primary))
                                .child(title_text),
                        ),
                );
            }

            if let Some(children) = node.get("children") {
                for el in render_children(children, node_key, depth, p, cx) {
                    card = card.child(el);
                }
            } else if let Some(text) = node.get("text").and_then(|v| v.as_str()) {
                card = card.child(rich_text_div(text, 12.5, p.c(&p.text_secondary), false, p));
            }
            card.into_any_element()
        }
        "row" => {
            let gap = node_gap(node, 8.0);
            let mut row = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(gap));
            if let Some(children) = node.get("children") {
                for el in render_children(children, node_key, depth, p, cx) {
                    row = row.child(el);
                }
            }
            row.into_any_element()
        }
        "column" | "col" => {
            let gap = node_gap(node, 6.0);
            let mut col = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(gap));
            if let Some(children) = node.get("children") {
                for el in render_children(children, node_key, depth, p, cx) {
                    col = col.child(el);
                }
            }
            col.into_any_element()
        }
        "text" => {
            let text = node_string(node, "text", "");
            let muted = node.get("muted").and_then(|v| v.as_bool()).unwrap_or(false);
            let size = node
                .get("size")
                .and_then(|v| v.as_f64())
                .map(|v| v.clamp(9.0, 32.0) as f32)
                .unwrap_or(12.5);
            let bold = node.get("bold").and_then(|v| v.as_bool()).unwrap_or(false);
            let color = if muted {
                p.c(&p.text_muted)
            } else {
                p.c(&p.text_primary)
            };
            rich_text_div(text, size, color, bold, p).into_any_element()
        }
        "markdown" => {
            // Lightweight line-based markdown layout with visual hierarchy (no squeezed gray wall):
            // - `# / ## / ###` headings -> larger semibold text with clean breathing room
            // - `- / *` list items -> geometric dot + aligned content
            // - `>` quotes -> 2px accent vertical bar container
            // - ``` fenced blocks -> rounded code surface in monospace font
            // Main program integration can later swap this function to the full Markdown renderer.
            let text = node_string(node, "text", "");
            let mut col = div().w_full().flex().flex_col().gap(px(4.));
            let mut in_code = false;
            let mut code_buf = String::new();

            for (idx, raw_line) in text.lines().enumerate() {
                let trimmed = raw_line.trim_start();
                if trimmed.starts_with("```") {
                    if in_code {
                        let code_clone = std::mem::take(&mut code_buf);
                        col = col.child(
                            div()
                                .w_full()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(6.))
                                .bg(p.c(&p.code_bg))
                                .font_family(MONO_FONT)
                                .text_size(px(11.5))
                                .line_height(px(17.))
                                .text_color(p.c(&p.text_primary))
                                .child(if code_clone.trim().is_empty() {
                                    " ".to_string()
                                } else {
                                    code_clone
                                }),
                        );
                        in_code = false;
                    } else {
                        in_code = true;
                        code_buf.clear();
                    }
                    continue;
                }
                if in_code {
                    if !code_buf.is_empty() {
                        code_buf.push('\n');
                    }
                    code_buf.push_str(raw_line);
                    continue;
                }

                if let Some(rest) = trimmed.strip_prefix("### ") {
                    col = col.child(rich_text_div(rest, 12.5, p.c(&p.text_primary), true, p));
                } else if let Some(rest) = trimmed.strip_prefix("## ") {
                    col = col.child(rich_text_div(rest, 13.5, p.c(&p.text_primary), true, p));
                } else if let Some(rest) = trimmed.strip_prefix("# ") {
                    col = col.child(rich_text_div(rest, 15., p.c(&p.text_primary), true, p));
                } else if let Some(rest) = trimmed
                    .strip_prefix("- ")
                    .or_else(|| trimmed.strip_prefix("* "))
                {
                    col = col.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(8.))
                            .child(
                                div()
                                    .w(px(4.))
                                    .h(px(4.))
                                    .mt(px(6.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(p.c(&p.text_muted)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(rich_text_div(
                                        rest,
                                        12.5,
                                        p.c(&p.text_primary),
                                        false,
                                        p,
                                    )),
                            ),
                    );
                } else if let Some(rest) = trimmed.strip_prefix("> ") {
                    col = col.child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .gap(px(8.))
                            .child(
                                div()
                                    .w(px(2.))
                                    .flex_shrink_0()
                                    .rounded(px(1.))
                                    .bg(p.c(&p.accent)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(rich_text_div(
                                        rest,
                                        12.5,
                                        p.c(&p.text_secondary),
                                        false,
                                        p,
                                    )),
                            ),
                    );
                } else if trimmed.is_empty() {
                    col = col.child(div().h(px(4.)));
                } else {
                    let _ = idx;
                    col = col.child(rich_text_div(
                        raw_line,
                        12.5,
                        p.c(&p.text_primary),
                        false,
                        p,
                    ));
                }
            }
            col.into_any_element()
        }
        "badge" => {
            let text = node_string(node, "text", "");
            let color_name = node_string(node, "color", "accent");
            let c = badge_color(color_name, p);
            let mut chip_bg = c;
            chip_bg.a = 0.14;
            div()
                .flex_shrink_0()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(chip_bg)
                .border_1()
                .border_color(c)
                .text_size(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c)
                .whitespace_nowrap()
                .child(text.to_string())
                .into_any_element()
        }
        "progress" => {
            let value = node
                .get("value")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0) as f32;
            let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let mut outer = div().w_full().flex().flex_col().gap(px(5.));
            if !label.is_empty() {
                outer = outer.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .text_color(p.c(&p.text_secondary))
                        .child(label.to_string()),
                );
            }
            let track = div()
                .w_full()
                .h(px(4.))
                .rounded(px(2.))
                .bg(p.c(&p.bg_hover))
                .flex()
                .flex_row()
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .flex_basis(px(0.))
                        .flex_grow(value.max(0.0001))
                        .flex_shrink(0.0)
                        .bg(p.c(&p.accent)),
                )
                .child(
                    div()
                        .h_full()
                        .flex_basis(px(0.))
                        .flex_grow((1.0 - value).max(0.0001))
                        .flex_shrink(0.0),
                );
            outer.child(track).into_any_element()
        }
        "button" => {
            let btn_id = node
                .get("id")
                .and_then(|v| v.as_str())
                .or_else(|| node.get("key").and_then(|v| v.as_str()))
                .unwrap_or("button")
                .to_string();
            let label = node_string(node, "label", "Run").to_string();
            let style = node_string(node, "style", "primary");
            let payload = node.get("payload").cloned().unwrap_or(Value::Null);
            let icon_name = node_string(node, "icon", "");

            let (bg, hover_bg, fg, border_col) = if style == "ghost" {
                (
                    p.c(&p.bg_elevated),
                    p.c(&p.bg_hover),
                    p.c(&p.text_secondary),
                    p.c(&p.border_subtle),
                )
            } else {
                let accent = p.c(&p.accent);
                let mut hover = accent;
                hover.a = 0.85;
                (accent, hover, p.c(&p.bg_base), accent)
            };

            let mut btn = div()
                .id(SharedString::from(format!("{}-btn-{}", node_key, btn_id)))
                .h(px(26.))
                .px(px(10.))
                .rounded(px(5.))
                .bg(bg)
                .border_1()
                .border_color(border_col)
                .hover(move |s| s.bg(hover_bg))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    push_dynamic_event(btn_id.clone(), payload.clone());
                    cx.refresh_windows();
                });

            if !icon_name.is_empty() {
                // Only existing icons can render; fallback to arrow-right when unknown.
                btn = btn.child(icon(icon_name, 11.5, fg));
            }
            btn.child(label).into_any_element()
        }
        "image" => {
            let path = node_string(node, "path", "");
            let max_h = node
                .get("max_height")
                .or_else(|| node.get("max_h"))
                .and_then(|v| v.as_f64())
                .map(|v| v.clamp(40.0, 800.0) as f32)
                .unwrap_or(180.);
            if path.is_empty() {
                return div().w_full().child(icon("image", 20., p.c(&p.text_muted))).into_any_element();
            }
            // Local absolute paths and file:// URLs use PathBuf/ImageSource conversion;
            // `img` handles both paths and URI strings via ImageSource.
            let src: gpui_kit::ImageSource = if path.starts_with("http://")
                || path.starts_with("https://")
                || path.starts_with("file://")
            {
                path.to_string().into()
            } else {
                PathBuf::from(path).into()
            };
            div()
                .w_full()
                .rounded(px(6.))
                .overflow_hidden()
                .bg(p.c(&p.bg_base))
                .child(
                    img(src)
                        .max_w_full()
                        .max_h(px(max_h))
                        .object_fit(ObjectFit::Contain)
                        .with_fallback({
                            let muted = p.c(&p.text_muted);
                            move || {
                                div()
                                    .p(px(10.))
                                    .child(icon("image", 18., muted))
                                    .into_any_element()
                            }
                        }),
                )
                .into_any_element()
        }
        "divider" => div()
            .w_full()
            .h(px(1.))
            .bg(p.c(&p.border_subtle))
            .into_any_element(),
        "metric" => {
            let label = node_string(node, "label", "Metric");
            let value = node.get("value").map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            }).unwrap_or_default();
            let unit = node_string(node, "unit", "");
            let accent = node_string(node, "color", "");
            let val_col = if accent.is_empty() { p.c(&p.accent) } else { p.c(&accent) };
            let mut val_el = div()
                .flex().flex_row().items_baseline().gap(px(4.))
                .child(div().text_size(px(17.)).font_weight(FontWeight::BOLD).text_color(val_col).child(value));
            if !unit.is_empty() {
                val_el = val_el.child(div().text_size(px(10.5)).text_color(p.c(&p.text_muted)).child(unit.to_string()));
            }
            div()
                .w_full().p(px(10.)).rounded(px(6.)).bg(p.c(&p.bg_elevated))
                .flex().flex_row().items_center().justify_between()
                .child(div().text_size(px(11.5)).text_color(p.c(&p.text_secondary)).child(label.to_string()))
                .child(val_el)
                .into_any_element()
        }
        "table" => {
            let cols: Vec<String> = node.get("columns").and_then(|v| v.as_array()).map(|a| {
                a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect()
            }).unwrap_or_default();
            let mut t = div().w_full().flex().flex_col().rounded(px(4.)).border_1().border_color(p.c(&p.border_subtle));
            if !cols.is_empty() {
                let mut hr = div().w_full().bg(p.c(&p.bg_elevated)).flex().flex_row();
                for c in &cols {
                    hr = hr.child(div().flex_1().px_2().py_1().text_size(px(10.5)).font_weight(FontWeight::MEDIUM).text_color(p.c(&p.text_secondary)).child(c.clone()));
                }
                t = t.child(hr);
            }
            if let Some(rows) = node.get("rows").and_then(|v| v.as_array()) {
                for r in rows.iter().take(MAX_DYNAMIC_UI_CHILDREN) {
                    let mut row_el = div().w_full().flex().flex_row().border_t_1().border_color(p.c(&p.border_subtle));
                    if let Some(cells) = r.as_array() {
                        for cell in cells.iter().take(64) {
                            let txt = cell.as_str().map(str::to_string).unwrap_or_else(|| cell.to_string());
                            row_el = row_el.child(div().flex_1().px_2().py_1().text_size(px(11.)).text_color(p.c(&p.text_primary)).child(txt));
                        }
                    }
                    t = t.child(row_el);
                }
            }
            t.into_any_element()
        }
        "spacer" => {
            div().w_full().h(px(clamp_spacer_height(node))).into_any_element()
        }
        // Native bridge pass-through for `setWidget` daemon payloads:
        // `{ widgetKey, widgetLines: [...] }` or `{ type: "setWidget", ... }`.
        "widget" | "setWidget" => {
            let lines = node.get("widgetLines").or_else(|| node.get("lines"));
            match lines {
                Some(v) if v.is_array() => {
                    let arr = v.as_array().cloned().unwrap_or_default();
                    if arr.is_empty() {
                        div().into_any_element()
                    } else {
                        render_text_lines(&arr, node_key, depth, p, cx)
                    }
                }
                _ => div().into_any_element(),
            }
        }
        _ => {
            if let Some(text) = node.get("text").and_then(|v| v.as_str()) {
                rich_text_div(text, 12.5, p.c(&p.text_primary), false, p).into_any_element()
            } else if let Some(children) = node.get("children") {
                let mut col = div().flex().flex_col().gap(px(4.)).w_full();
                for el in render_children(children, node_key, depth, p, cx) {
                    col = col.child(el);
                }
                col.into_any_element()
            } else {
                div().into_any_element()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Extension UI dialog cards (`select` | `confirm` | `input` | `editor`)
// ---------------------------------------------------------------------------

fn ensure_ext_input(
    req_id: &str,
    initial: &str,
    placeholder: &str,
    req_id_for_enter: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> Option<Entity<InputState>> {
    if let Some(e) = EXT_INPUTS.with(|m| m.borrow().get(req_id).cloned()) {
        return Some(e);
    }
    for h in cx.windows() {
        let init = initial.to_string();
        let ph = placeholder.to_string();
        let created = h.update(cx, |_v, window, app_cx| {
            app_cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(ph);
                if !init.is_empty() {
                    s.set_value(init, window, cx);
                }
                s
            })
        });
        if let Ok(ent) = created {
            let rid = req_id_for_enter.to_string();
            cx.subscribe(&ent, move |_this, emitter, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let val = emitter.read(cx).value().to_string();
                    clear_extension_inputs(&rid);
                    push_reply(ExtensionUiReply {
                        request_id: rid.clone(),
                        value: Some(val),
                        confirmed: None,
                        cancelled: None,
                    });
                    cx.refresh_windows();
                }
            })
            .detach();
            EXT_INPUTS.with(|m| m.borrow_mut().insert(req_id.to_string(), ent.clone()));
            return Some(ent);
        }
    }
    None
}

fn ensure_ext_editor(
    req_id: &str,
    prefill: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> Option<Entity<TextareaState>> {
    if let Some(e) = EXT_EDITORS.with(|m| m.borrow().get(req_id).cloned()) {
        return Some(e);
    }
    for h in cx.windows() {
        let init = prefill.to_string();
        let created = h.update(cx, |_v, window, app_cx| {
            app_cx.new(|cx| {
                let mut s = TextareaState::new(window, cx);
                if !init.is_empty() {
                    s.set_value(init, window, cx);
                }
                s
            })
        });
        if let Ok(ent) = created {
            EXT_EDITORS.with(|m| m.borrow_mut().insert(req_id.to_string(), ent.clone()));
            return Some(ent);
        }
    }
    None
}

pub fn render_extension_ui_request(
    req_id: &str,
    method: &str,
    title: &str,
    message: &str,
    options: &[String],
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let accent = p.c(&p.accent);
    let border_strong = p.c(&p.border_strong);
    let border_subtle = p.c(&p.border_subtle);
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let bg_hover = p.c(&p.bg_hover);

    let method_icon = match method {
        "select" => "layers",
        "confirm" => "shield",
        "editor" => "code",
        "input" => "pencil",
        _ => "command",
    };

    let mut card = div()
        .w(px(360.))
        .max_w_full()
        .flex()
        .flex_col()
        .gap(px(12.))
        .p(px(14.))
        .rounded(px(8.))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(border_strong)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    // Header: method icon + title + cancel icon button (always able to unblock extension).
    let cancel_rid = req_id.to_string();
    let cancel_icon_btn = div()
        .id(SharedString::from(format!("ext-cancel-x-{}", req_id)))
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
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cancel_extension_ui_request(&cancel_rid);
            cx.refresh_windows();
        })
        .tooltip(tip("Cancel request".to_string()))
        .child(icon("x", 12., text_muted));

    let header_title = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(text_primary)
                .child(title.to_string()),
        );

    // For `confirm` the message body carries the question detail; for `select` it may
    // carry optional helper context; for `input` message doubles as placeholder hint.
    // For `input`, `message` carries `payload.placeholder` (shown inside the field);
    // for `editor`, `message` carries `payload.prefill` (loaded into the editor).
    let show_message_body = method == "confirm"
        || (method == "select" && !message.is_empty());

    card = card.child(
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(8.))
            .child(icon(method_icon, 15., accent).into_element())
            .child(header_title)
            .child(cancel_icon_btn),
    );

    if show_message_body {
        card = card.child(rich_text_div(message, 12., text_muted, false, p));
    }

    match method {
        "select" => {
            let mut opts_col = div().w_full().flex().flex_col().gap(px(5.));
            for (idx, opt) in options.iter().enumerate() {
                let opt_val = opt.clone();
                let rid = req_id.to_string();
                let opt_id = SharedString::from(format!("ext-opt-{}-{}", req_id, idx));
                let opt_text = opt.clone();
                let hover_border = accent;
                opts_col = opts_col.child(
                    div()
                        .id(opt_id)
                        .w_full()
                        .min_h(px(30.))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(5.))
                        .bg(p.c(&p.bg_elevated))
                        .border_1()
                        .border_color(border_subtle)
                        .hover(move |s| s.bg(bg_hover).border_color(hover_border))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            clear_extension_inputs(&rid);
                            push_reply(ExtensionUiReply {
                                request_id: rid.clone(),
                                value: Some(opt_val.clone()),
                                confirmed: None,
                                cancelled: None,
                            });
                            cx.refresh_windows();
                        })
                        .child(
                            div()
                                .w(px(6.))
                                .h(px(6.))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(p.c(&p.text_faint)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.))
                                .text_color(text_primary)
                                .child(opt_text),
                        ),
                );
            }
            card = card.child(opts_col);
        }
        "confirm" => {
            let yes_rid = req_id.to_string();
            let no_rid = req_id.to_string();

            let confirm_btn = div()
                .id(SharedString::from(format!("ext-confirm-yes-{}", req_id)))
                .flex_1()
                .h(px(28.))
                .rounded(px(5.))
                .bg(accent)
                .hover(move |s| s.bg(p.c(&p.accent).alpha(0.85)))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    clear_extension_inputs(&yes_rid);
                    push_reply(ExtensionUiReply {
                        request_id: yes_rid.clone(),
                        value: None,
                        confirmed: Some(true),
                        cancelled: None,
                    });
                    cx.refresh_windows();
                })
                .child(icon("check", 12., p.c(&p.bg_base)))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.c(&p.bg_base))
                        .child("Confirm"),
                );

            let cancel_btn = div()
                .id(SharedString::from(format!("ext-confirm-no-{}", req_id)))
                .flex_1()
                .h(px(28.))
                .rounded(px(5.))
                .bg(p.c(&p.bg_elevated))
                .border_1()
                .border_color(border_subtle)
                .hover(move |s| s.bg(bg_hover))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(p.c(&p.text_secondary))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    // Official confirm fallback is `{ confirmed: false }` when a dialog
                    // resolves false; explicit dismissal uses `cancelled: true` for
                    // prompt-style aborts, so Cancel on confirm replies `confirmed: false`
                    // matching TUI semantics while the header X replies `cancelled: true`.
                    push_reply(ExtensionUiReply {
                        request_id: no_rid.clone(),
                        value: None,
                        confirmed: Some(false),
                        cancelled: None,
                    });
                    cx.refresh_windows();
                })
                .child("Cancel");

            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(8.))
                    .child(cancel_btn)
                    .child(confirm_btn),
            );
        }
        "input" => {
            let placeholder = if message.is_empty() {
                "Enter value".to_string()
            } else {
                message.to_string()
            };
            if let Some(ent) =
                ensure_ext_input(req_id, "", &placeholder, req_id, cx)
            {
                let input_bg = p.c(&p.bg_input);
                let input_el = Input::new(&ent)
                    .small()
                    .w_full()
                    .h(px(30.))
                    .appearance(true)
                    .bordered(true)
                    .cleanable(true)
                    .bg(input_bg)
                    .border_color(border_subtle)
                    .text_size(px(12.));

                let submit_rid = req_id.to_string();
                let submit_ent = ent.clone();
                let submit_btn = div()
                    .id(SharedString::from(format!("ext-input-submit-{}", req_id)))
                    .h(px(28.))
                    .px(px(12.))
                    .rounded(px(5.))
                    .bg(accent)
                    .hover(move |s| s.bg(p.c(&p.accent).alpha(0.85)))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.c(&p.bg_base))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let val = submit_ent.read(cx).value().to_string();
                        clear_extension_inputs(&submit_rid);
                        push_reply(ExtensionUiReply {
                            request_id: submit_rid.clone(),
                            value: Some(val),
                            confirmed: None,
                            cancelled: None,
                        });
                        cx.refresh_windows();
                    })
                    .child("Submit");

                card = card
                    .child(input_el)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(submit_btn),
                    );
            }
        }
        "editor" => {
            // In daemon `editor`, `message` carries `payload.prefill` from the main app.
            if let Some(ent) = ensure_ext_editor(req_id, message, cx) {
                let input_bg = p.c(&p.bg_input);
                let editor_el = Textarea::new(&ent)
                    .small()
                    .w_full()
                    .min_h(px(96.))
                    .appearance(true)
                    .bordered(true)
                    .bg(input_bg)
                    .border_color(border_subtle)
                    .text_size(px(12.));

                let submit_rid = req_id.to_string();
                let submit_ent = ent.clone();
                let submit_btn = div()
                    .id(SharedString::from(format!("ext-editor-submit-{}", req_id)))
                    .h(px(28.))
                    .px(px(12.))
                    .rounded(px(5.))
                    .bg(accent)
                    .hover(move |s| s.bg(p.c(&p.accent).alpha(0.85)))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.c(&p.bg_base))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let val = submit_ent.read(cx).value().to_string();
                        clear_extension_inputs(&submit_rid);
                        push_reply(ExtensionUiReply {
                            request_id: submit_rid.clone(),
                            value: Some(val),
                            confirmed: None,
                            cancelled: None,
                        });
                        cx.refresh_windows();
                    })
                    .child("Submit");

                card = card
                    .child(editor_el)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(submit_btn),
                    );
            }
        }
        _ => {
            // Fallback for unknown methods: render as a dismissible notice with Close.
            let rid = req_id.to_string();
            card = card.child(
                div()
                    .h(px(28.))
                    .px(px(12.))
                    .rounded(px(5.))
                    .bg(p.c(&p.bg_elevated))
                    .cursor_pointer()
                    .id(SharedString::from(format!("ext-fallback-dismiss-{}", req_id)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(11.5))
                    .text_color(text_primary)
                    .on_click(move |_, _, cx| {
                        push_reply(ExtensionUiReply {
                            request_id: rid.clone(),
                            value: None,
                            confirmed: None,
                            cancelled: Some(true),
                        });
                        cx.refresh_windows();
                    })
                    .child("Dismiss"),
            );
        }
    }

    card.into_any_element()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_styled_text_handles_utf8_and_unclosed_markers() {
        let c = Hsla::default();
        let (clean, spans) = inline_styled_text("中文 **加粗** 和 `代码` 和 **未闭合", c, c);
        assert_eq!(clean, "中文 加粗 和 代码 和 **未闭合");
        assert_eq!(spans.len(), 2);
        assert_eq!(&clean[spans[0].0.clone()], "加粗");
        assert_eq!(&clean[spans[1].0.clone()], "代码");
    }

    #[test]
    fn spacer_height_clamps_untrusted_values() {
        assert_eq!(clamp_spacer_height(&json!({ "height": -50.0 })), 0.0);
        assert_eq!(clamp_spacer_height(&json!({ "height": 99999.0 })), 240.0);
        assert_eq!(clamp_spacer_height(&json!({ "height": "bad" })), 8.0);
        assert_eq!(clamp_spacer_height(&json!({ "height": 16 })), 16.0);
    }
}
