use gpui_kit::{
    div, px, AnyView, App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, FontStyle, FontWeight,
    GlobalElementId, HighlightStyle, Hsla, InspectorElementId, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, StyledText, TextLayout, UnderlineStyle, Window,
};
use std::cell::RefCell;
use std::ops::Range;
use gpui_kit::prelude::*;
use crate::components::scroll_scope::{scroll_id_2, ScopedScrollableElement};
use crate::components::types::{AgentMessageProps, CodeCellProps, DiffProps, SpawnProps};
use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";

fn role_relation_icon(role: &str, color: Hsla) -> Option<gpui_kit::Svg> {
    let name = match role {
        "sibling" => "sibling",
        "child" => "git-fork",
        "parent" => "arrow-up-right",
        _ => return None,
    };
    Some(icon(name, 12., color))
}

/// Standalone 24x24 icon jump button. Stops mouse-down and click bubbling so
/// pressing it never toggles the outer card in place.
fn jump_icon_btn(
    id: String,
    icon_name: &str,
    icon_color: Hsla,
    hover_bg: Hsla,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(SharedString::from(id))
        .w(px(24.))
        .h(px(24.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(icon(icon_name, 12.5, icon_color))
}

/// Human user input: quiet left quote bar, minimal neutral surface.
#[allow(dead_code)]
pub fn user_card(p: &ThemePalette, text: &str) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(6.))
        .bg(p.card_bg())
        .py(px(8.))
        .px(px(12.))
        .flex()
        .flex_row()
        .gap(px(12.))
        .child(p.render_accent_bar(p.c(&p.border_strong)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .w_full()
                .text_size(px(12.5))
                .line_height(px(20.))
                .text_color(p.c(&p.text_primary))
                .child(text.to_string()),
        )
}

/// Selectable variant of `user_card` used in conversation flow for cross-line drag selection.
pub fn user_card_selectable(
    p: &ThemePalette,
    text: &str,
    block_key: &str,
    agent_idx: usize,
    _cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    use crate::components::chat_interaction::SelectableText;
    let sel_bg = p.c(&p.accent).alpha(0.38);
    let leaf_id = crate::components::chat_interaction::extract_leaf_id_from_block_key(block_key);
    let seg = SelectableText::new(
        if text.is_empty() { " " } else { text },
        block_key,
        leaf_id,
        agent_idx,
        None,
        sel_bg,
        Vec::new(),
    )
    .with_group_key(block_key.to_string())
    .with_segment_id(format!("user-seg-{}", block_key), 0);
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(6.))
        .bg(p.card_bg())
        .py(px(8.))
        .px(px(12.))
        .flex()
        .flex_row()
        .gap(px(12.))
        .child(p.render_accent_bar(p.c(&p.border_strong)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .w_full()
                .text_size(px(12.5))
                .line_height(px(20.))
                .text_color(p.c(&p.text_primary))
                .cursor_text()
                .on_mouse_down(gpui_kit::MouseButton::Right, {
                    let leaf_ctx = leaf_id.to_string();
                    let key_ctx = block_key.to_string();
                    let text_ctx = text.to_string();
                    move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
                        crate::components::chat_interaction::open_context_menu_for_block(&leaf_ctx, &key_ctx, &text_ctx, f32::from(ev.position.x), f32::from(ev.position.y), agent_idx, None);
                        cx.stop_propagation();
                    }
                })
                .child(seg),
        )
        .into_any_element()
}


/// First-class inter-agent message card. Clicking the body toggles in place.
pub fn agent_message_card(
    p: &ThemePalette,
    c: &AgentMessageProps,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> impl IntoElement {
    let card_key = c.card_key.clone();
    let toggle_key = card_key.clone();
    let peer_idx = c.peer_agent_idx;

    let role_color = if c.peer_role == "sibling" {
        p.c(&p.sibling)
    } else {
        p.c(&p.agent_msg)
    };
    let dir_icon = if c.direction_in { "mail" } else { "send" };
    let delivery_ok = c.delivery.contains("ok") || c.delivery.contains("已");
    let dot_color = if delivery_ok {
        p.c(&p.success)
    } else {
        p.c(&p.text_faint)
    };

    let relation_icon = role_relation_icon(c.peer_role.as_str(), role_color);

    let focus_btn = jump_icon_btn(
        format!("{}-focus", card_key),
        "arrow-up-right",
        p.c(&p.text_secondary),
        p.c(&p.bg_hover),
    )
    .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Focus agent").build(w, cx))
    .on_click(cx.listener(move |this, _, _, cx| {
        cx.stop_propagation();
        this.focus_agent(peer_idx, cx);
    }));

    let beside_btn = jump_icon_btn(
        format!("{}-beside", card_key),
        "branch",
        p.c(&p.text_secondary),
        p.c(&p.bg_hover),
    )
    .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Open in split").build(w, cx))
    .on_click(cx.listener(move |this, _, _, cx| {
        cx.stop_propagation();
        this.open_agent_beside(peer_idx, cx);
    }));

    let toggle_key_hdr = toggle_key.clone();
    let header = div()
        .id(SharedString::from(format!("am-card-hdr-{}", card_key)))
        .w_full()
        .min_w_0()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle_block(&toggle_key_hdr, cx);
        }))
        .flex()
        .items_center()
        .gap(px(7.))
        .child(icon(dir_icon, 13., role_color))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(role_color)
                .child(c.peer_name.clone()),
        )
        .when_some(relation_icon, |d, ic| d.child(ic))
        .child(div().flex_1().min_w(px(4.)))
        .child(
            div()
                .w(px(6.))
                .h(px(6.))
                .flex_shrink_0()
                .rounded_full()
                .bg(dot_color),
        )
        .child(focus_btn)
        .child(beside_btn);

    // Body text and fold logic
    let lines: Vec<&str> = c.body.split('\n').collect();
    let total_lines = lines.len();
    let is_long = total_lines > 12 || c.body.chars().count() > 600;
    let mut body_col = div().w_full().min_w_0().flex().flex_col();

    if is_long && !c.expanded {
        let shown = lines.iter().take(5).copied().collect::<Vec<_>>().join("\n");
        let remaining = total_lines.saturating_sub(5);
        body_col = body_col
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(12.5))
                    .line_height(px(20.))
                    .text_color(p.c(&p.text_primary))
                    .child(shown),
            )
            .child(
                div()
                    .pt(px(5.))
                    .flex()
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(p.c(&p.bg_hover))
                            .text_size(px(10.5))
                            .line_height(px(14.))
                            .text_color(p.c(&p.text_muted))
                            .child(format!("+ {} lines", remaining)),
                    ),
            );
    } else {
        body_col = body_col.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(12.5))
                .line_height(px(20.))
                .text_color(p.c(&p.text_primary))
                .child(c.body.clone()),
        );
    }

    let mut content = div()
        .flex_1()
        .min_w_0()
        .w_full()
        .py(px(9.))
        .px(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(header)
        .child(body_col);

    if c.expanded {
        let reply_idx = c.peer_agent_idx;
        let reply_hover_bg = p.c(&p.bg_hover);
        let reply_btn = div()
            .id(SharedString::from(format!("{}-reply", card_key)))
            .h(px(24.))
            .px(px(7.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(5.))
            .rounded(px(4.))
            .border_1()
            .border_color(p.c(&p.border_subtle))
            .cursor_pointer()
            .hover(move |s| s.bg(reply_hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.reply_to_agent(reply_idx, cx);
            }))
            .tooltip(crate::components::sidebar::tip_fn("Reply to agent".to_string()))
            .child(icon("corner-down-left", 12., p.c(&p.text_secondary)));

        let footer = div()
            .w_full()
            .min_w_0()
            .pt(px(8.))
            .mt(px(1.))
            .border_t_1()
            .border_color(p.c(&p.border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.))
                    .text_size(px(10.5))
                    .line_height(px(16.))
                    .text_color(p.c(&p.text_muted))
                    .child(
                        div()
                            .text_color(p.c(&p.text_secondary))
                            .child(c.delivery.clone()),
                    )
                    .when(!c.time.trim().is_empty(), |d| d.child(div().child(c.time.clone()))),
            )
            .child(reply_btn);

        content = content.child(footer);
    }

    let _ = toggle_key;
    div()
        .id(SharedString::from(format!("am-card-{}", card_key)))
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(6.))
        .bg(p.card_bg())
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_row()
        .child(
            div()
                .w(px(p.accent_bar_width()))
                .self_stretch()
                .flex_shrink_0()
                .bg(p.role_accent_bar(role_color)),
        )
        .child(content)
}

thread_local! {
    static SPAWN_STATUS_OVERRIDES: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

pub(crate) fn set_spawn_card_status(card_key: &str, status: &str) {
    SPAWN_STATUS_OVERRIDES.with(|m| {
        m.borrow_mut().insert(card_key.to_string(), status.to_string());
    });
}

fn spawn_card_status_for(card_key: &str) -> &'static str {
    SPAWN_STATUS_OVERRIDES.with(|m| {
        let b = m.borrow();
        match b.get(card_key).map(String::as_str) {
            Some("running") => "running",
            Some("idle") => "idle",
            Some("inactive") => "inactive",
            _ => "idle",
        }
    })
}

/// Pure helper: collapse task whitespace and truncate safely on UTF-8 boundaries for the one-line preview.
pub(crate) fn spawn_task_preview(task: &str, max_chars: usize) -> String {
    crate::components::rich_value::summarize_preview(task, max_chars)
}

/// Deduplicate Spawn blocks by child identity (child_name trimmed, fallback child_agent_idx).
/// Used by tests and mirrors the conversation render guard.
#[allow(dead_code)]
pub(crate) fn dedup_spawn_identities<'a>(items: &'a [(String, usize)]) -> Vec<usize> {
    let mut seen = std::collections::HashSet::new();
    let mut keep = Vec::new();
    for (i, (name, idx)) in items.iter().enumerate() {
        let k = if !name.trim().is_empty() { format!("name:{}", name.trim()) } else { format!("idx:{}", idx) };
        if seen.insert(k) {
            keep.push(i);
        }
    }
    keep
}

/// Independent agent spawn card: child name, one-line task summary, live status badge,
/// expand chevron (model details), and explicit Open / Beside buttons with unique IDs.
pub fn spawn_card(
    p: &ThemePalette,
    c: &SpawnProps,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> impl IntoElement {
    let card_key = c.card_key.clone();
    let child_idx = c.child_agent_idx;
    let valid_child = child_idx != usize::MAX;

    let status = spawn_card_status_for(&card_key);
    let (status_label, status_col, status_dot_col) = match status {
        "running" => ("Running", p.c(&p.running), p.c(&p.running)),
        "inactive" => ("Inactive", p.c(&p.text_faint), p.c(&p.text_faint)),
        _ => ("Idle", p.c(&p.text_muted), p.c(&p.idle)),
    };

    let is_open = c.expanded;
    let toggle_key = card_key.clone();
    let toggle_btn = div()
        .id(SharedString::from(format!("{}-toggle", card_key)))
        .w(px(24.))
        .h(px(24.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .cursor_pointer()
        .hover(|s| s.bg(p.c(&p.bg_hover)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| { cx.stop_propagation(); })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.toggle_block(&toggle_key, cx);
        }))
        .child(icon(if is_open { "chevron-down" } else { "chevron-right" }, 13., p.c(&p.text_muted)));

    let open_btn = jump_icon_btn(
        format!("{}-open", card_key),
        "arrow-up-right",
        p.c(&p.text_secondary),
        p.c(&p.bg_hover),
    )
    .debug_selector({
        let d = format!("{}-open-debug", card_key);
        move || d.clone()
    })
    .on_click(cx.listener(move |this, _, _, cx| {
        cx.stop_propagation();
        if child_idx < this.sessions.len() && child_idx != usize::MAX {
            this.open_session_in_main_pane(child_idx, cx);
        }
    }));

    let beside_btn = jump_icon_btn(
        format!("{}-beside", card_key),
        "split-right",
        p.c(&p.text_secondary),
        p.c(&p.bg_hover),
    )
    .debug_selector({
        let d = format!("{}-beside-debug", card_key);
        move || d.clone()
    })
    .on_click(cx.listener(move |this, _, _, cx| {
        cx.stop_propagation();
        if child_idx < this.sessions.len() && child_idx != usize::MAX {
            this.open_agent_beside(child_idx, cx);
        }
    }));

    let display_name = if c.child_name.trim().is_empty() { "child agent" } else { c.child_name.trim() };
    let task_preview = spawn_task_preview(&c.task, 140);

    let header_row = div()
        .w_full()
        .min_w_0()
        .px(px(12.))
        .py(px(8.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .w(px(26.))
                .h(px(26.))
                .flex_shrink_0()
                .rounded(px(5.))
                .border_1()
                .border_color(p.c(&p.border_subtle))
                .bg(p.c(&p.bg_base))
                .flex()
                .items_center()
                .justify_center()
                .child(icon("git-fork", 13., p.c(&p.agent_msg))),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .min_w_0()
                                .max_w(px(260.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .text_size(px(12.5))
                                .line_height(px(18.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.c(&p.text_primary))
                                .child(display_name.to_string()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.c(&p.bg_elevated))
                                .border_1()
                                .border_color(p.c(&p.border_subtle))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .child(div().w(px(5.)).h(px(5.)).rounded_full().bg(status_dot_col))
                                .child(div().text_size(px(9.5)).line_height(px(12.)).text_color(status_col).child(status_label)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .truncate()
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .text_color(p.c(&p.text_muted))
                        .child(if task_preview.is_empty() { "Spawned sub-agent session".to_string() } else { task_preview }),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .when(valid_child, |d| d.child(open_btn).child(beside_btn))
                .child(toggle_btn),
        );

    let mut card = div()
        .id(SharedString::from(format!("spawn-card-{}", card_key)))
        .debug_selector({
            let d = format!("spawn-card-debug-{}", card_key);
            move || d.clone()
        })
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(5.))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .child(header_row);

    if is_open {
        let full_task = if c.task.trim().is_empty() { "No task description recorded.".to_string() } else { c.task.trim().to_string() };
        let mut detail = div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .px(px(12.))
            .py(px(8.))
            .border_t_1()
            .border_color(p.c(&p.border_subtle))
            .bg(p.c(&p.bg_base).alpha(0.35))
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .line_height(px(17.))
                    .text_color(p.c(&p.text_secondary))
                    .child(full_task),
            );
        if !c.model.trim().is_empty() {
            detail = detail.child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .font_family(MONO_FONT)
                    .text_size(px(10.5))
                    .line_height(px(15.))
                    .text_color(p.c(&p.text_muted))
                    .child(c.model.clone()),
            );
        }
        card = card.child(detail);
    }

    card
}

const PY_KEYWORDS: &[&str] = &[
    "from", "import", "for", "in", "if", "else", "elif", "return", "def", "async", "await",
    "while", "with", "as", "try", "except", "finally", "raise", "yield", "lambda", "pass", "break",
    "continue", "class", "not", "and", "or", "is", "del", "global", "nonlocal", "assert",
];

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Produce byte-range highlights for one line of Python. Plain identifiers and
/// punctuation are left out so they inherit `text_primary` from the row container.
fn highlight_python_line(
    line: &str,
    vars: &[String],
    kw_col: Hsla,
    str_col: Hsla,
    num_col: Hsla,
    comment_col: Hsla,
    var_col: Hsla,
    fn_col: Hsla,
) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let n = chars.len();
    let mut out: Vec<(std::ops::Range<usize>, HighlightStyle)> = Vec::new();
    let mut i = 0usize;

    while i < n {
        let (b_start, ch) = chars[i];

        if ch == '#' {
            out.push((
                b_start..line.len(),
                HighlightStyle {
                    color: Some(comment_col),
                    font_style: Some(FontStyle::Italic),
                    ..Default::default()
                },
            ));
            break;
        }

        // Strings with optional single-char prefix (f/r/b)
        let mut quote_idx = i;
        let mut prefixed_str = false;
        if matches!(ch, 'f' | 'r' | 'b' | 'F' | 'R' | 'B')
            && i + 1 < n
            && matches!(chars[i + 1].1, '"' | '\'')
        {
            quote_idx = i + 1;
            prefixed_str = true;
        }

        if matches!(ch, '"' | '\'') || prefixed_str {
            let q = chars[quote_idx].1;
            let mut j = quote_idx + 1;
            while j < n {
                let cj = chars[j].1;
                if cj == '\\' {
                    j += 2;
                    continue;
                }
                if cj == q {
                    j += 1;
                    break;
                }
                j += 1;
            }
            let byte_end = if j >= n { line.len() } else { chars[j].0 };
            out.push((
                b_start..byte_end,
                HighlightStyle {
                    color: Some(str_col),
                    ..Default::default()
                },
            ));
            i = j;
            continue;
        }

        // Numbers
        if ch.is_ascii_digit() {
            let mut j = i + 1;
            while j < n {
                let cj = chars[j].1;
                if cj.is_ascii_alphanumeric() || cj == '.' || cj == '_' {
                    j += 1;
                } else {
                    break;
                }
            }
            let byte_end = if j >= n { line.len() } else { chars[j].0 };
            out.push((
                b_start..byte_end,
                HighlightStyle {
                    color: Some(num_col),
                    ..Default::default()
                },
            ));
            i = j;
            continue;
        }

        // Keywords and persistent variables
        if is_ident_start(ch) {
            let mut j = i + 1;
            while j < n && is_ident_char(chars[j].1) {
                j += 1;
            }
            let byte_end = if j >= n { line.len() } else { chars[j].0 };
            let word = &line[b_start..byte_end];
            if PY_KEYWORDS.contains(&word) {
                out.push((
                    b_start..byte_end,
                    HighlightStyle {
                        color: Some(kw_col),
                        ..Default::default()
                    },
                ));
            } else if vars.iter().any(|v| v == word) {
                out.push((
                    b_start..byte_end,
                    HighlightStyle {
                        color: Some(var_col),
                        underline: Some(UnderlineStyle {
                            thickness: px(1.),
                            color: Some(var_col),
                            wavy: false,
                        }),
                        ..Default::default()
                    },
                ));
            }
            else {
                // Function call detection: identifier followed by '(' -> code_fn color
                let mut look = j;
                while look < n && chars[look].1 == ' ' { look += 1; }
                let is_call = look < n && chars[look].1 == '(';
                if is_call {
                    out.push((
                        b_start..byte_end,
                        HighlightStyle { color: Some(fn_col), ..Default::default() },
                    ));
                }
            }
            i = j;
            continue;
        }

        i += 1;
    }

    out
}


#[allow(dead_code)]
fn code_line_el(
    line: &str,
    vars: &[String],
    p: &ThemePalette,
    row_h: f32,
    muted_row: bool,
) -> gpui_kit::Div {
    let line_text = if line.is_empty() { " ".to_string() } else { line.to_string() };
    let highlights = if muted_row {
        Vec::new()
    } else {
        highlight_python_line(
            line,
            vars,
            p.c(&p.code_kw),
            p.c(&p.code_str),
            p.c(&p.code_num),
            p.c(&p.code_comment),
            p.c(&p.agent_msg),
            p.c(&p.code_fn),
        )
    };

    let text_color = if muted_row {
        p.c(&p.text_muted)
    } else {
        p.c(&p.text_primary)
    };

    div()
        .w_full()
        .h(px(row_h))
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_color(text_color)
        .child(
            StyledText::new(line_text)
                .with_highlights(highlights),
        )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodeCellOpenState {
    pub code_open: bool,
    pub output_open: bool,
    pub code_explicit: bool,
    pub output_explicit: bool,
    pub full_code: bool,
    pub closed_explicitly: bool,
    pub last_c_expanded: bool,
}

impl CodeCellOpenState {
    pub fn from_default(code_default: bool) -> Self {
        Self {
            code_open: code_default,
            output_open: false,
            code_explicit: false,
            output_explicit: false,
            full_code: false,
            closed_explicitly: false,
            last_c_expanded: false,
        }
    }

}

thread_local! {
    static CODE_CELL_OPEN_OVERRIDES: std::cell::RefCell<std::collections::HashMap<String, bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static CODE_CELL_SPLIT_OPEN: std::cell::RefCell<std::collections::HashMap<String, CodeCellOpenState>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static EXPANDED_KEYS_THIS_FRAME: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

pub(crate) fn code_cell_is_expanded(card_key: &str, default_open: bool) -> bool {
    CODE_CELL_OPEN_OVERRIDES.with(|m| m.borrow().get(card_key).copied()).unwrap_or(default_open)
}

/// Tracks whether `card_key` is in `app.expanded_blocks` on the current render pass, recorded
/// via `note_expanded_block_key` from layout or from `c.expanded` in `code_cell_card`.
#[allow(dead_code)]
fn mark_expanded_block_key(card_key: &str, present: bool) {
    EXPANDED_KEYS_THIS_FRAME.with(|s| {
        let mut set = s.borrow_mut();
        if present { set.insert(card_key.to_string()); } else { set.remove(card_key); }
    });
}

#[allow(dead_code)]
fn is_in_expanded_blocks(card_key: &str) -> bool {
    EXPANDED_KEYS_THIS_FRAME.with(|s| s.borrow().contains(card_key))
}

/// Resolve independent code/output visibility for a Python card, isolated by `card_key`.
/// `explicit_expanded_prop` is `c.expanded` (from `app.expanded_blocks` via layout.rs):
/// a fresh transition to true (or initial true without an explicit local close) forces
/// BOTH code and output open so explicit expansion and tests always win.
pub(crate) fn resolve_code_cell_open(
    card_key: &str,
    code_default: bool,
    explicit_expanded_prop: bool,
) -> CodeCellOpenState {
    CODE_CELL_SPLIT_OPEN.with(|sm| {
        let mut map = sm.borrow_mut();
        let mut st = map.get(card_key).copied().unwrap_or_else(|| {
            let mut s = CodeCellOpenState::from_default(code_default);
            s.last_c_expanded = explicit_expanded_prop;
            s
        });
        if explicit_expanded_prop {
            let newly_expanded = !st.last_c_expanded;
            if newly_expanded || !st.closed_explicitly {
                st.code_open = true;
                st.output_open = true;
                st.full_code = true;
            }
        } else {
            st.closed_explicitly = false;
            // Preserve explicit full_code choice (user clicked "show all N lines"); collapse paths clear it explicitly.
        }
        st.last_c_expanded = explicit_expanded_prop;
        if let Some(slot) = map.get_mut(card_key) {
            *slot = st;
        } else {
            map.insert(card_key.to_string(), st);
        }
        st
    })
}

fn set_code_cell_code_open(card_key: &str, code_default: bool, open: bool, full_code: bool) {
    CODE_CELL_SPLIT_OPEN.with(|sm| {
        let mut map = sm.borrow_mut();
        let mut st = map.get(card_key).copied().unwrap_or_else(|| CodeCellOpenState::from_default(code_default));
        st.code_open = open;
        st.full_code = full_code;
        st.code_explicit = true;
        st.closed_explicitly = !open;
        map.insert(card_key.to_string(), st);
    });
}

fn set_code_cell_output_open(card_key: &str, code_default: bool, open: bool) {
    CODE_CELL_SPLIT_OPEN.with(|sm| {
        let mut map = sm.borrow_mut();
        let mut st = map.get(card_key).copied().unwrap_or_else(|| CodeCellOpenState::from_default(code_default));
        st.output_open = open;
        st.output_explicit = true;
        if !open {
            st.closed_explicitly = true;
        }
        map.insert(card_key.to_string(), st);
    });
}

thread_local! {
    static CARD_COPIED_AT: RefCell<std::collections::HashMap<String, std::time::Instant>> =
        RefCell::new(std::collections::HashMap::new());
}

fn card_recently_copied(key: &str) -> bool {
    CARD_COPIED_AT.with(|m| {
        m.borrow()
            .get(key)
            .map(|t| t.elapsed() < std::time::Duration::from_millis(1500))
            .unwrap_or(false)
    })
}

fn render_card_copy_button(
    btn_id: String,
    dbg_id: String,
    text_to_copy: String,
    tip_idle: &'static str,
    p: &ThemePalette,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let copied = card_recently_copied(&btn_id);
    let icon_name = if copied { "check" } else { "copy" };
    let icon_color = if copied { p.c(&p.success) } else { p.c(&p.text_muted) };
    let hover_bg = p.c(&p.bg_hover);
    let tip = if copied { "Copied" } else { tip_idle };
    let key_click = btn_id.clone();
    let mut btn = div()
        .id(SharedString::from(btn_id))
        .debug_selector(move || dbg_id.clone())
        .h(px(20.))
        .flex_shrink_0()
        .rounded(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(3.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(tip).build(w, cx))
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            cx.stop_propagation();
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text_to_copy.clone()));
            CARD_COPIED_AT.with(|m| m.borrow_mut().insert(key_click.clone(), std::time::Instant::now()));
            let task_key = key_click.clone();
            cx.spawn(async move |weak, async_cx| {
                async_cx
                    .background_executor()
                    .timer(std::time::Duration::from_millis(1550))
                    .await;
                let _ = weak.update(async_cx, |_app, cx| {
                    CARD_COPIED_AT.with(|m| m.borrow_mut().remove(&task_key));
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
        }))
        .child(icon(icon_name, 11.5, icon_color));
    if copied {
        btn = btn
            .px(px(6.))
            .bg(p.c(&p.success).alpha(0.12))
            .child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(icon_color)
                    .child("Copied"),
            );
    } else {
        btn = btn.w(px(22.));
    }
    btn
}

fn extract_bash_from_pos(s: &str, open_paren: usize) -> Option<String> {
    let bytes = s.as_bytes();
    let mut j = open_paren + 1;
    while j < bytes.len() && (bytes[j] as char).is_ascii_whitespace() {
        j += 1;
    }
    // Optional string prefixes: f, r, b, u, fr, rf, br, rb
    let mut prefix_count = 0;
    while j < bytes.len() && prefix_count < 2 {
        let c = bytes[j] as char;
        if matches!(c, 'f' | 'F' | 'r' | 'R' | 'b' | 'B' | 'u' | 'U') {
            j += 1;
            prefix_count += 1;
        } else {
            break;
        }
    }
    while j < bytes.len() && (bytes[j] as char).is_ascii_whitespace() {
        j += 1;
    }
    if j >= bytes.len() || (bytes[j] != b'"' && bytes[j] != b'\'') {
        return None;
    }
    let quote = bytes[j];
    let triple = j + 2 < bytes.len() && bytes[j + 1] == quote && bytes[j + 2] == quote;
    let qlen = if triple { 3 } else { 1 };
    j += qlen;
    let mut out = String::new();
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\\' && j + 1 < bytes.len() {
            if let Some(nc) = s.get(j + 1..).and_then(|rest| rest.chars().next()) {
                match nc {
                    'n' | 't' => out.push(' '),
                    'r' => {}
                    _ => out.push(nc),
                }
                j += 1 + nc.len_utf8();
                continue;
            }
        }
        if b == quote {
            if !triple {
                break;
            }
            if j + 2 < bytes.len() && bytes[j + 1] == quote && bytes[j + 2] == quote {
                break;
            }
        }
        // Decode UTF-8 char properly from remainder
        let ch = s[j..].chars().next()?;
        out.push(ch);
        j += ch.len_utf8();
    }
    Some(out)
}

/// Extract the command string inside a Python `bash("...")` / `bash('...')` / `bash(f'...')` call
/// and return a compact one-line `bash: <command>` summary (max 80 chars).
pub(crate) fn bash_command_summary(code: &str) -> Option<String> {
    let mut from = 0usize;
    while from < code.len() {
        let rel = code[from..].find("bash")?;
        let abs = from + rel;
        let prev_ok = abs == 0 || {
            let c = code[..abs].chars().next_back().unwrap();
            !(c.is_ascii_alphanumeric() || c == '_')
        };
        // Ensure the token after `bash` is `(` (possibly with whitespace), not `bash_cmd` etc.
        let after = &code[abs + 4..];
        let trimmed_after = after.trim_start();
        let next_after_token_ok = trimmed_after.starts_with('(');
        if prev_ok && next_after_token_ok {
            let open_paren_abs = abs + 4 + (after.len() - trimmed_after.len());
            if let Some(raw_cmd) = extract_bash_from_pos(code, open_paren_abs) {
                let cmd = raw_cmd.split_whitespace().collect::<Vec<_>>().join(" ");
                if !cmd.is_empty() {
                    return Some(format!("bash: {}", one_line_trunc(&cmd, 80)));
                }
            }
        }
        from = abs + 4;
    }
    None
}

fn one_line_trunc(s: &str, max_chars: usize) -> String {
    if max_chars == 0 { return String::new(); }
    let mut out = String::with_capacity(max_chars + 8);
    let mut pending_space = false;
    let mut count = 0usize;
    for c in s.chars() {
        if c.is_whitespace() {
            if !out.is_empty() { pending_space = true; }
            continue;
        }
        if pending_space {
            if count >= max_chars {
                return format!("{}...", out.chars().take(max_chars.saturating_sub(3)).collect::<String>());
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            return format!("{}...", out.chars().take(max_chars.saturating_sub(3)).collect::<String>());
        }
        out.push(c);
        count += 1;
    }
    out
}

/// One-line summary representing what the code block executes (or did execute).
pub(crate) fn code_cell_code_summary(code: &str, has_output: bool, status: &str) -> String {
    if let Some(b) = bash_command_summary(code) {
        return b;
    }
    for raw in code.lines() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
            continue;
        }
        return one_line_trunc(t, 88);
    }
    if status == "running" {
        return "Running Python cell...".to_string();
    }
    if has_output {
        "Executed Python cell (code not in snapshot)".to_string()
    } else {
        "Executed Python cell".to_string()
    }
}

/// Short right-aligned output brief such as `stdout: 13092` or `result: {...}`.
fn code_cell_output_brief(stdout: &str, result: &str, stderr: &str, status: &str) -> String {
    if status == "error" && !stderr.trim().is_empty() {
        return format!("stderr: {}", one_line_trunc(stderr, 40));
    }
    if !result.trim().is_empty() {
        let r = crate::components::rich_value::summarize_preview(result, 40);
        return format!("result: {}", r);
    }
    // Stream only enough non-banner text for a 40-char brief instead of joining megabytes of stdout.
    let mut brief_src = String::with_capacity(256);
    for l in stdout.lines().take(64) {
        let t = l.trim();
        if t.is_empty() || t.contains("Starting Python kernel") || t.starts_with("Running... Starting") {
            continue;
        }
        brief_src.push_str(t);
        brief_src.push('\n');
        if brief_src.len() > 512 { break; }
    }
    if !brief_src.is_empty() {
        return format!("stdout: {}", one_line_trunc(&brief_src, 40));
    }
    String::new()
}

/// Clean collapsed receipt preview: strip noisy kernel startup banners once the cell is past startup,
/// and return a concise Running label when nothing has been produced yet.
pub(crate) fn code_cell_receipt_preview(stdout: &str, result: &str, stderr: &str, status: &str) -> String {
    let pick = if !result.trim().is_empty() && status != "running" {
        result
    } else if !stderr.trim().is_empty() && status == "error" {
        stderr
    } else {
        stdout
    };
    let mut src = String::with_capacity(256);
    for l in pick.lines().take(64) {
        let t = l.trim();
        if t.is_empty() || t.contains("Starting Python kernel") || t.starts_with("Running... Starting") {
            continue;
        }
        src.push_str(t);
        src.push('\n');
        if src.len() > 512 { break; }
    }
    if src.is_empty() {
        return String::new();
    }
    crate::components::rich_value::summarize_preview(&src, 80)
}

/// Refined Python execution cell. No Jupyter `In`/`Out` labels.
/// Two independent per-card states: `code_open` (code area) and `output_open` (output area).
/// - Default collapsed mode (`code_expanded_by_default() == false`): one compact receipt line.
///   Clicking the row expands BOTH full code and output.
/// - Default expanded mode (`code_expanded_by_default() == true`): code preview shown by default.
///   Collapsing the code shows a receipt row whose click toggles output.
/// Cards listed in `app.expanded_blocks` always force both code and output open.
pub(crate) struct CodeCellRefProps<'a> {
    pub card_key: &'a str,
    pub session_idx: usize,
    pub code: &'a str,
    pub status: &'a str,
    pub duration: &'a str,
    pub result: &'a str,
    pub stdout: &'a str,
    pub stderr: &'a str,
    pub expanded: bool,
    pub persistent_vars: &'a [String],
}

#[allow(dead_code)]
pub fn code_cell_card(
    p: &ThemePalette,
    c: &CodeCellProps,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> impl IntoElement {
    let r = CodeCellRefProps {
        card_key: c.card_key.as_str(),
        session_idx: c.session_idx,
        code: c.code.as_str(),
        status: c.status.as_str(),
        duration: c.duration.as_str(),
        result: c.result.as_str(),
        stdout: c.stdout.as_str(),
        stderr: c.stderr.as_str(),
        expanded: c.expanded,
        persistent_vars: c.persistent_vars.as_slice(),
    };
    code_cell_card_ref(p, &r, cx)
}

pub(crate) fn code_cell_card_ref(
    p: &ThemePalette,
    c: &CodeCellRefProps<'_>,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let card_key = c.card_key.to_string();
    let weak_app_for_code = cx.weak_entity();
    let session_idx_for_block = c.session_idx;
    let toggle_key = card_key.clone();
    let code_chevron_key = card_key.clone();
    let receipt_key = card_key.clone();

    let code_default = crate::components::code_display_prefs::code_expanded_by_default();
    let open_state = resolve_code_cell_open(&card_key, code_default, c.expanded);
    let code_open = open_state.code_open;
    // Live streaming output: while a cell is running and stdout/stderr is arriving,
    // automatically show the output pane (unless the user explicitly collapsed it).
    let live_streaming_active = c.status == "running"
        && (!c.stdout.trim().is_empty() || !c.stderr.trim().is_empty())
        && !open_state.closed_explicitly;
    let output_open = open_state.output_open || live_streaming_active;
    let full_code = open_state.full_code;

    let chevron = if code_open { "chevron-down" } else { "chevron-right" };

    let (status_icon, status_color) = match c.status {
        "ok" => ("check", p.c(&p.success)),
        "running" => ("clock", p.c(&p.running)),
        "error" => ("x", p.c(&p.error)),
        _ => ("circle", p.c(&p.text_faint)),
    };

    let has_any_output = !c.stdout.trim().is_empty() || !c.result.trim().is_empty() || !c.stderr.trim().is_empty();
    let meta = crate::components::markdown::chat_history_cache::code_summary_and_lines_cached(c.code, c.status, has_any_output, code_default);
    let code_summary = meta.0.clone();
    let non_empty_lines = meta.1;
    let output_brief = code_cell_output_brief(c.stdout, c.result, c.stderr, c.status);

    // Primary row action:
    // - Default collapsed mode: toggle code + output together.
    // - Default expanded mode: when code is open, collapse code; when code is collapsed, toggle output.
    let has_code = !c.code.trim().is_empty();
    let c_expanded_prop = c.expanded;
    let primary_action = move |_this: &mut PrimeAgentApp, cx: &mut gpui_kit::Context<PrimeAgentApp>| {
        if !has_code {
            let cur = resolve_code_cell_open(&toggle_key, code_default, c_expanded_prop);
            set_code_cell_output_open(&toggle_key, code_default, !cur.output_open);
        } else if !code_default {
            let cur = resolve_code_cell_open(&toggle_key, code_default, c_expanded_prop);
            let next_open = !(cur.code_open && cur.output_open);
            set_code_cell_code_open(&toggle_key, code_default, next_open, true);
            set_code_cell_output_open(&toggle_key, code_default, next_open);
        } else {
            let cur = resolve_code_cell_open(&toggle_key, code_default, c_expanded_prop);
            if cur.code_open {
                set_code_cell_code_open(&toggle_key, code_default, false, false);
                set_code_cell_output_open(&toggle_key, code_default, false);
            } else {
                set_code_cell_code_open(&toggle_key, code_default, true, true);
                set_code_cell_output_open(&toggle_key, code_default, true);
            }
        }
        cx.notify();
    };

    let primary_for_bar = primary_action.clone();

    let toolbar_hover = p.c(&p.bg_hover);
    let mut toolbar = div()
        .id(SharedString::from(format!("code-bar-{}", card_key)))
        .debug_selector({
            let d = format!("code-bar-debug-{}", card_key);
            move || d.clone()
        })
        .w_full()
        .h(px(28.))
        .min_w_0()
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .hover(move |s| s.bg(toolbar_hover))
        .when(code_open || output_open, |b| b.border_b_1().border_color(p.c(&p.border_subtle)))
        .on_click(cx.listener(move |_this, _, _, cx| {
            primary_for_bar(_this, cx);
        }))
        // Code-specific toggle (chevron + Python badge): toggles code area only.
        .child(
            div()
                .id(SharedString::from(format!("code-toggle-{}", card_key)))
                .debug_selector({
                    let d = format!("code-toggle-debug-{}", card_key);
                    move || d.clone()
                })
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .on_click(cx.listener(move |_this, _, _, cx| {
                    let cur = resolve_code_cell_open(&code_chevron_key, code_default, c_expanded_prop);
                    let next = !cur.code_open;
                    set_code_cell_code_open(&code_chevron_key, code_default, next, next);
                    if !next && !code_default {
                        // In collapsed-default mode keep the pair consistent when collapsing via chevron.
                        set_code_cell_output_open(&code_chevron_key, code_default, false);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(icon(chevron, 12., p.c(&p.text_muted)))
                .child(icon(status_icon, 11., status_color))
                .child(
                    div()
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .text_color(p.c(&p.text_muted))
                        .child("Python"),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_family(MONO_FONT)
                .text_size(px(10.5))
                .line_height(px(14.))
                .text_color(if c.status == "error" { p.c(&p.diff_del_text) } else { p.c(&p.text_secondary) })
                .child(code_summary.clone()),
        );

    // Right-side metadata: duration, code line count, concise output brief.
    let mut meta = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(10.))
        .font_family(MONO_FONT)
        .text_size(px(10.))
        .line_height(px(14.));

    if !output_brief.is_empty() {
        meta = meta.child(
            div()
                .min_w_0()
                .max_w(px(220.))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(if c.status == "error" { p.c(&p.diff_del_text) } else { p.c(&p.text_muted) })
                .child(format!("\u{2193} {}", output_brief)),
        );
    }
    if non_empty_lines > 0 && !code_default {
        meta = meta.child(
            div()
                .flex_shrink_0()
                .text_color(p.c(&p.text_faint))
                .child(format!("\u{2191} {} lines", non_empty_lines)),
        );
    }
    if !c.duration.trim().is_empty() && c.duration.trim() != "--" {
        meta = meta.child(
            div()
                .flex_shrink_0()
                .text_color(p.c(&p.text_faint))
                .child(c.duration.to_string()),
        );
    }
    if has_code {
        meta = meta.child(render_card_copy_button(
            format!("code-copy-{}", card_key),
            format!("code-copy-debug-{}", card_key),
            c.code.to_string(),
            "Copy code",
            p,
            cx,
        ));
    }
    toolbar = toolbar.child(meta);

    // Code body with fold thresholds: ONLY build rows and interactive SelectableText elements
    // when the code area is actually open. A collapsed card must never materialize its code tree.
    let code_section: Option<gpui_kit::Div> = if code_open && has_code {
        let trimmed_code = c.code.trim_end_matches(['\n', '\r']);
        let total = trimmed_code.split('\n').count().max(1);

        enum RowItem {
            Line(String),
            Ellipsis,
        }

        let rows: Vec<RowItem> = if full_code || total <= 24 {
            trimmed_code.split('\n').map(|l| RowItem::Line(l.strip_suffix('\r').unwrap_or(l).to_string())).collect()
        } else if total <= 80 {
            let mut v = Vec::with_capacity(12);
            for l in trimmed_code.split('\n').take(8) {
                v.push(RowItem::Line(l.strip_suffix('\r').unwrap_or(l).to_string()));
            }
            v.push(RowItem::Ellipsis);
            for l in trimmed_code.split('\n').skip(total - 3) {
                v.push(RowItem::Line(l.strip_suffix('\r').unwrap_or(l).to_string()));
            }
            v
        } else {
            let mut v = Vec::with_capacity(7);
            for l in trimmed_code.split('\n').take(6) {
                v.push(RowItem::Line(l.strip_suffix('\r').unwrap_or(l).to_string()));
            }
            v.push(RowItem::Ellipsis);
            v
        };

        let code_sel_key = format!("code-body-{}", card_key);
        let mut code_col = div()
            .debug_selector(move || code_sel_key.clone())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .bg(p.c(&p.code_bg))
            .font_family(MONO_FONT)
            .text_size(px(11.5))
            .line_height(px(18.))
            .px(px(12.))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(0.));

        let mut code_row_idx = 0usize;
        for row in rows {
            code_row_idx += 1;
            match row {
                RowItem::Line(l) => {
                    let line_sel_key = format!("code-line-sel-{}-{}", card_key, code_row_idx);
                    code_col = code_col.child(
                        div().debug_selector(move || line_sel_key.clone()).w_full().h_auto().min_h(px(18.)).min_w_0().overflow_hidden().whitespace_normal()
                            .cursor_text()
                            .text_size(px(11.5)).line_height(px(18.)).font_family(MONO_FONT)
                            .child(inline_interactive_code_line(
                                &l,
                                c.persistent_vars,
                                c.session_idx,
                                &card_key,
                                code_row_idx,
                                p,
                                weak_app_for_code.clone(),
                            )),
                    );
                }
                RowItem::Ellipsis => {
                    let more_count = total.saturating_sub(code_row_idx).max(1);
                    let ck_more = card_key.clone();
                    let cd_open = crate::components::code_display_prefs::code_expanded_by_default();
                    let lbl_more = format!("... (click to show all {} lines)", total);
                    code_col = code_col.child(
                        div()
                            .id(SharedString::from(format!("code-more-{}-{}", card_key, code_row_idx)))
                            .w_full()
                            .min_h(px(20.))
                            .cursor_pointer()
                            .overflow_hidden()
                            .text_color(p.c(&p.accent))
                            .hover(|s| s.bg(p.c(&p.bg_hover)))
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_ev, _w, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_ev, _w, cx: &mut gpui_kit::App| {
                                CODE_CELL_SPLIT_OPEN.with(|m| {
                                    let mut st = m.borrow_mut().get(&ck_more).copied().unwrap_or_else(|| CodeCellOpenState::from_default(cd_open));
                                    st.code_open = true;
                                    st.full_code = true;
                                    st.code_explicit = true;
                                    st.closed_explicitly = false;
                                    m.borrow_mut().insert(ck_more.clone(), st);
                                });
                                let _ = more_count;
                                cx.refresh_windows();
                                if let Some(app_ent) = crate::MAIN_APP.with(|m| m.borrow().as_ref().and_then(|h| h.upgrade())) {
                                    let _ = app_ent.update(cx, |_app, acx| { acx.notify(); });
                                }
                            })
                            .child(lbl_more),
                    );
                }
            }
        }
        Some(code_col)
    } else {
        None
    };

    // Build card shell. Never render an empty code box (`code_col` requires `has_code`).
    let mut card = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(5.))
        .bg(p.c(&p.code_bg))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col();

    let show_toolbar = code_open || !code_default;
    if show_toolbar {
        card = card.child(toolbar);
        if let Some(cc) = code_section {
            card = card.child(cc);
        }
    }

    // Receipt / output footer
    if output_open {
        let mut out_col = div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .border_t_1()
            .border_color(p.c(&p.border_subtle))
            .px(px(12.))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(6.));

        let cleaned_stdout: std::borrow::Cow<'_, str> = if c.status == "running" {
            let mut s = String::new();
            for l in c.stdout.lines().take(4000) {
                if l.trim().contains("Starting Python kernel") || l.trim().starts_with("Running... Starting") {
                    continue;
                }
                if !s.is_empty() { s.push('\n'); }
                s.push_str(l);
            }
            std::borrow::Cow::Owned(s)
        } else {
            std::borrow::Cow::Borrowed(c.stdout)
        };
        let stdout_ref = cleaned_stdout.as_ref();
        let has_stdout = !stdout_ref.trim().is_empty();
        let has_result = !c.result.trim().is_empty();
        let has_stderr = !c.stderr.trim().is_empty();

        if has_stdout || has_result || has_stderr {
            let mut combined_out = String::new();
            for part in [stdout_ref, c.result, c.stderr] {
                if !part.trim().is_empty() {
                    if !combined_out.is_empty() {
                        combined_out.push('\n');
                    }
                    combined_out.push_str(part);
                }
            }
            let out_label = if crate::i18n::locale().starts_with("zh") {
                "输出"
            } else {
                "Output"
            };
            out_col = out_col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.c(&p.text_faint))
                            .child(out_label),
                    )
                    .child(render_card_copy_button(
                        format!("code-copy-output-{}", card_key),
                        format!("code-copy-output-debug-{}", card_key),
                        combined_out,
                        "Copy output",
                        p,
                        cx,
                    )),
            );
        }

        if has_stdout {
            let a_stdout = crate::components::markdown::chat_history_cache::analyze_stdout_cached(stdout_ref);
            let has_rich_segments = a_stdout.segments.iter().any(|seg| matches!(seg, crate::components::rich_value::OutputSegment::Rich { .. }));
            let stdout_raw = stdout_raw_mode(&card_key);
            let stdout_expanded = stdout_full_expanded(&card_key);
            let is_long_stdout = stdout_ref.len() > 1800 || stdout_ref.lines().count() > 28;

            // Output toolbar: overall Rich / Text switch (never stacked) + Show full output toggle.
            if has_rich_segments || is_long_stdout {
                let ck_rich = card_key.clone();
                let ck_text = card_key.clone();
                let ck_exp = card_key.clone();
                let mk_mode_btn = |suffix: &str, label: &str, active: bool, is_raw: bool, ck: String, cx: &mut gpui_kit::Context<PrimeAgentApp>| -> gpui_kit::AnyElement {
                    let dbg = format!("code-stdout-mode-debug-{}-{}", card_key, suffix);
                    div()
                        .id(SharedString::from(format!("code-stdout-mode-{}-{}", card_key, suffix)))
                        .debug_selector(move || dbg.clone())
                        .cursor_pointer()
                        .px(px(7.))
                        .py(px(1.))
                        .rounded(px(3.))
                        .text_size(px(10.))
                        .text_color(if active { p.c(&p.accent) } else { p.c(&p.text_muted) })
                        .bg(if active { p.c(&p.bg_selected) } else { p.c(&p.bg_card) })
                        .border_1()
                        .border_color(p.c(&p.border_subtle))
                        .hover(|s| s.bg(p.c(&p.bg_hover)))
                        .on_click(cx.listener(move |_this, _ev, _w, cx| {
                            set_stdout_raw_mode(&ck, is_raw);
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(label.to_string())
                        .into_any_element()
                };
                let mut bar = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.));
                if has_rich_segments {
                    bar = bar.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .child(mk_mode_btn("rich", "Rich", !stdout_raw, false, ck_rich, cx))
                            .child(mk_mode_btn("text", "Text", stdout_raw, true, ck_text, cx)),
                    );
                } else {
                    bar = bar.child(div().flex_1());
                }
                if is_long_stdout {
                    let exp_label = if stdout_expanded { "Collapse output" } else { "Show full output" };
                    let exp_dbg = format!("code-stdout-expand-debug-{}", card_key);
                    bar = bar.child(
                        div()
                            .id(SharedString::from(format!("code-stdout-expand-{}", card_key)))
                            .debug_selector(move || exp_dbg.clone())
                            .cursor_pointer()
                            .px(px(7.))
                            .py(px(1.))
                            .rounded(px(3.))
                            .text_size(px(10.))
                            .text_color(p.c(&p.accent))
                            .bg(p.c(&p.bg_card))
                            .border_1()
                            .border_color(p.c(&p.border_subtle))
                            .hover(|s| s.bg(p.c(&p.bg_hover)))
                            .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                toggle_stdout_full_expanded(&ck_exp);
                                cx.stop_propagation();
                                cx.notify();
                            }))
                            .child(exp_label),
                    );
                }
                out_col = out_col.child(bar);
            }

            // Build the content column ONCE in either Raw text mode OR Rich segment mode (never both).
            let stdout_content_dbg = format!("code-stdout-content-{}", card_key);
            let mut content_col = div()
                .debug_selector(move || stdout_content_dbg.clone())
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(6.))
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .line_height(px(17.));

            if stdout_raw {
                let ord_base = 100_000usize;
                content_col = content_col.child(render_selectable_plain_text(
                    stdout_ref,
                    &format!("{}:stdout", card_key),
                    &card_key,
                    session_idx_for_block,
                    ord_base,
                    p,
                    true,
                ));
            } else {
                let mut ord = 100_000usize;
                for (seg_idx, seg) in a_stdout.segments.iter().enumerate() {
                    match seg {
                        crate::components::rich_value::OutputSegment::Text(t) => {
                            if !t.trim().is_empty() {
                                content_col = content_col.child(render_selectable_plain_text(
                                    t,
                                    &format!("{}:stdout", card_key),
                                    &card_key,
                                    session_idx_for_block,
                                    ord,
                                    p,
                                    true,
                                ));
                            }
                            ord += t.lines().count().max(1) + 4;
                        }
                        crate::components::rich_value::OutputSegment::Rich { value, .. } => {
                            // Each literal span gets its own stable instance_id so each Structured
                            // component has independent tree collapse and Structured / Raw toggle.
                            let inst = format!("cell-stdout-{}-seg{}", card_key, seg_idx);
                            let rv_state = crate::components::rich_value::RichViewState::new(inst);
                            content_col = content_col.child(crate::components::rich_value::render_rich_value(value, &rv_state, cx));
                        }
                    }
                }
            }

            if is_long_stdout && !stdout_expanded {
                // Collapsed preview keeps a bounded height WITH internal vertical scroll so all
                // output stays reachable/selectable, plus the Show full output button above.
                let stdout_scroll_id = scroll_id_2("code-stdout-scroll", session_idx_for_block, &card_key);
                let stdout_scroll_dbg = stdout_scroll_id.to_string();
                out_col = out_col.child(
                    div()
                        .debug_selector(move || stdout_scroll_dbg.clone())
                        .w_full()
                        .min_w_0()
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .max_h(px(300.))
                                .overflow_y_scrollbar_id(stdout_scroll_id)
                                .child(content_col),
                        ),
                );
            } else {
                // Either short output or explicitly expanded: show full height without clipping.
                out_col = out_col.child(content_col);
            }
        }

        let res_trim = c.result.trim();
        let out_trim = stdout_ref.trim();
        let result_dup_in_stdout = has_stdout && !res_trim.is_empty()
            && (res_trim == out_trim || out_trim.contains(res_trim));
        if has_result && !result_dup_in_stdout {
            let rv = crate::components::markdown::chat_history_cache::rich_result_cached(c.result);
            if rv.is_structured() {
                let rv_state = crate::components::rich_value::RichViewState::new(format!("cell-res-{}", card_key));
                out_col = out_col.child(crate::components::rich_value::render_rich_value(&rv, &rv_state, cx));
            } else {
                let res_col = div()
                    .w_full()
                    .min_w_0()
                    .rounded(px(4.))
                    .bg(p.c(&p.bg_card))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .p(px(8.))
                    .child(render_selectable_plain_text(
                        c.result,
                        &format!("{}:result", card_key),
                        &card_key,
                        session_idx_for_block,
                        500_000,
                        p,
                        false,
                    ));
                out_col = out_col.child(res_col);
            }
        }

        if has_stderr {
            out_col = out_col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .rounded(px(4.))
                    .bg(p.c(&p.diff_del_bg))
                    .px(px(10.))
                    .py(px(6.))
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .line_height(px(17.))
                    .text_color(p.c(&p.diff_del_text))
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(12.))
                            .flex_shrink_0()
                            .flex()
                            .pt(px(2.))
                            .child(icon("x", 10., p.c(&p.error))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .w_full()
                            .cursor_text()
                            .child(selectable_plain_lines(
                                c.stderr,
                                &format!("{}:stderr", card_key),
                                &card_key,
                                &format!("{}:stderr", card_key),
                                session_idx_for_block,
                                700_000,
                                p.c(&p.accent).alpha(0.38),
                                p.c(&p.diff_del_text),
                            )),
                    ),
            );
        }

        if !has_stdout && !has_result && !has_stderr {
            out_col = out_col.child(
                div()
                    .text_size(px(10.5))
                    .text_color(p.c(&p.text_faint))
                    .child("No output"),
            );
        }

        card = card.child(out_col);
    }

    // Compact single-line execution receipt:
    // - Mode 2 (`code_default == true`): shown as the collapsed row when code is closed, or as a
    //   preview line beneath code when output is closed. Row click toggles OUTPUT only.
    // - Mode 1 (`code_default == false`): only reached if code chevron toggled state independently;
    //   its row click expands both code and output together.
    if code_default && (!code_open || !output_open) {
        let preview_text = if !output_brief.is_empty() {
            output_brief.clone()
        } else {
            code_cell_receipt_preview(c.stdout, c.result, c.stderr, c.status)
        };
        let receipt_chev = if code_open { "chevron-down" } else { "chevron-right" };
        let toggle_key_r = receipt_key.clone();
        let code_chev_key_r = card_key.clone();
        let summary_r = code_summary.clone();
        let mut receipt = div()
            .id(SharedString::from(format!("code-receipt-{}", card_key)))
            .debug_selector({
                let d = format!("code-receipt-debug-{}", card_key);
                move || d.clone()
            })
            .w_full()
            .min_w_0()
            .h(px(28.))
            .flex_shrink_0()
            .px(px(12.))
            .cursor_pointer()
            .when(code_open || output_open, |b| b.border_t_1().border_color(p.c(&p.border_subtle)))
            .flex()
            .items_center()
            .gap(px(8.))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(10.5))
            .text_color(p.c(&p.text_muted))
            .on_click(cx.listener(move |_this, _, _, cx| {
                let cur = resolve_code_cell_open(&toggle_key_r, code_default, c_expanded_prop);
                if !code_default && !cur.code_open {
                    set_code_cell_code_open(&toggle_key_r, code_default, true, true);
                    set_code_cell_output_open(&toggle_key_r, code_default, true);
                } else {
                    set_code_cell_output_open(&toggle_key_r, code_default, !cur.output_open);
                }
                cx.notify();
            }))
            // Code chevron button inside collapsed row: toggles code only.
            .child(
                div()
                    .id(SharedString::from(format!("code-receipt-code-btn-{}", card_key)))
                    .debug_selector({
                        let d = format!("code-receipt-code-btn-debug-{}", card_key);
                        move || d.clone()
                    })
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        let cur = resolve_code_cell_open(&code_chev_key_r, code_default, c_expanded_prop);
                        let next = !cur.code_open;
                        set_code_cell_code_open(&code_chev_key_r, code_default, next, next);
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .child(icon(receipt_chev, 11., p.c(&p.text_muted)))
                    .child(icon(status_icon, 11., status_color))
                    .child(
                        div()
                            .text_color(p.c(&p.text_muted))
                            .child("Python"),
                    ),
            );

        if !summary_r.is_empty() {
            let receipt_src = if !c.result.trim().is_empty() { c.result }
                else if !c.stderr.trim().is_empty() { c.stderr }
                else { c.stdout };
            let receipt_full = crate::components::markdown::chat_history_cache::shared_block_text(receipt_src);
            receipt = receipt.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(MONO_FONT)
                    .text_color(p.c(&p.text_secondary))
                    .on_mouse_down(gpui_kit::MouseButton::Right, {
                        let full = receipt_full.clone();
                        let bk = format!("{}:receipt", card_key);
                        move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
                            crate::components::chat_interaction::open_plain_text_menu(&bk, &bk, &full, f32::from(ev.position.x), f32::from(ev.position.y));
                            cx.stop_propagation();
                            cx.refresh_windows();
                        }
                    })
                    .child(summary_r),
            );
        }

        if c.status == "running" {
            let dur_trim = c.duration.trim();
            let running_label = if !dur_trim.is_empty() && dur_trim != "--" {
                format!("Running ({})", dur_trim)
            } else {
                "Running".to_string()
            };
            receipt = receipt.child(
                div()
                    .flex_shrink_0()
                    .text_color(p.c(&p.running))
                    .child(running_label),
            );
        } else if !c.duration.trim().is_empty() && c.duration.trim() != "--" {
            receipt = receipt.child(
                div()
                    .flex_shrink_0()
                    .font_family(MONO_FONT)
                    .text_size(px(10.))
                    .text_color(p.c(&p.text_faint))
                    .child(c.duration.to_string()),
            );
        }

        if !preview_text.is_empty() {
            let out_prefix = if crate::i18n::locale().starts_with("zh") {
                "| 输出:"
            } else {
                "| Output:"
            };
            receipt = receipt.child(
                div()
                    .flex_shrink(1.0)
                    .min_w_0()
                    .max_w(px(260.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(MONO_FONT)
                    .text_size(px(10.))
                    .text_color(if c.status == "error" {
                        p.c(&p.diff_del_text)
                    } else {
                        p.c(&p.text_muted)
                    })
                    .child(format!("{} {}", out_prefix, preview_text)),
            );
        }

        card = card.child(receipt);
    }

    if let Some(peek) = crate::components::code_vars::active_peek() {
        if peek.card_key == card_key {
            card = card.child(
                div().w_full().px_2p5().py_2().border_t_1().border_color(p.c(&p.border_subtle))
                    .child(crate::components::code_vars::render_variable_peek_snapshot(&peek, p, cx))
            );
        }
    }
    card
}


// ---------------------------------------------------------------------------
// Inline variable hover + click-to-Inspect code line with full drag selection.
// ---------------------------------------------------------------------------


thread_local! {
    static CODE_VAR_HOVER_STATE: RefCell<Option<(String, usize, usize, usize, String)>> = const { RefCell::new(None) };
    static PENDING_CODE_VAR_CLICK: RefCell<Option<(String, usize, usize, String, Point<Pixels>)>> = const { RefCell::new(None) };
    static INLINE_TOOLTIP_VIEW_CACHE: RefCell<Option<(String, AnyView)>> = const { RefCell::new(None) };
    static STDOUT_RAW_MODES: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
    static STDOUT_FULL_EXPANDED: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
}

pub(crate) fn stdout_raw_mode(card_key: &str) -> bool {
    STDOUT_RAW_MODES.with(|s| s.borrow().contains(card_key))
}

fn set_stdout_raw_mode(card_key: &str, raw: bool) {
    STDOUT_RAW_MODES.with(|s| {
        let mut m = s.borrow_mut();
        if raw { m.insert(card_key.to_string()); } else { m.remove(card_key); }
    });
}

pub(crate) fn stdout_full_expanded(card_key: &str) -> bool {
    STDOUT_FULL_EXPANDED.with(|s| s.borrow().contains(card_key))
}

fn toggle_stdout_full_expanded(card_key: &str) {
    STDOUT_FULL_EXPANDED.with(|s| {
        let mut m = s.borrow_mut();
        if m.contains(card_key) { m.remove(card_key); } else { m.insert(card_key.to_string()); }
    });
}

fn byte_index_at(layout: &TextLayout, text: &str, pos: Point<Pixels>) -> usize {
    let raw = match layout.index_for_position(pos) {
        Ok(i) | Err(i) => i,
    };
    let mut i = raw.min(text.len());
    while i > 0 && !text.is_char_boundary(i) { i -= 1; }
    i
}

fn var_range_at(pos: Point<Pixels>, bounds: Bounds<Pixels>, layout: &TextLayout, text: &str, var_ranges: &[(Range<usize>, String)]) -> Option<(Range<usize>, String)> {
    if !bounds.contains(&pos) {
        return None;
    }
    let idx = byte_index_at(layout, text, pos);
    var_ranges.iter().find(|(r, _)| (idx >= r.start && idx <= r.end) || (idx == text.len() && r.end == idx)).cloned()
}

fn selectable_plain_lines(
    text: &str,
    block_key: &str,
    leaf_id: &str,
    group_key: &str,
    session_idx: usize,
    ord_start: usize,
    sel_bg: Hsla,
    text_color: Hsla,
) -> gpui_kit::Div {
    let trimmed = text.trim_matches('\n');
    let body = if trimmed.is_empty() { text } else { trimmed };
    let mut col = div()
        .debug_selector({
            let bk = block_key.to_string();
            move || format!("stdout-selectable-block-{}", bk)
        })
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .font_family(MONO_FONT)
        .text_size(px(11.))
        .line_height(px(17.))
        .text_color(text_color)
        .cursor_text();
    const MAX_PLAIN_LINES: usize = 2000;
    let total_lines = body.split('\n').count();
    for (li, raw_ln) in body.split('\n').take(MAX_PLAIN_LINES).enumerate() {
        let line = raw_ln.trim_end_matches('\r');
        let display = if line.is_empty() { " ".to_string() } else { line.to_string() };
        let seg_id = format!("stdout-seg:{}:{}", block_key, ord_start + li);
        let sel = crate::components::chat_interaction::SelectableText::new(
            &display, block_key, leaf_id, session_idx, None, sel_bg, Vec::new(),
        )
        .with_plain_menu(true)
        .with_group_key(group_key.to_string())
        .with_segment_id(seg_id, ord_start + li)
        .with_logical_text(line);
        col = col.child(
            div()
                .w_full()
                .min_w_0()
                .h_auto()
                .min_h(px(17.))
                .whitespace_normal()
                .cursor_text()
                .child(sel),
        );
    }
    if total_lines > MAX_PLAIN_LINES {
        col = col.child(
            div()
                .w_full()
                .min_h(px(17.))
                .text_color(text_color)
                .child(format!("... (showing first {} of {} lines; right-click Copy All for full text)", MAX_PLAIN_LINES, total_lines)),
        );
    }
    let bk_menu = block_key.to_string();
    let lid_menu = leaf_id.to_string();
    let full_menu = text.to_string();
    col.on_mouse_down(gpui_kit::MouseButton::Right, move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
        let t = crate::components::chat_interaction::group_logical_text(&bk_menu).unwrap_or_else(|| full_menu.clone());
        crate::components::chat_interaction::open_plain_text_menu(&lid_menu, &bk_menu, &t, f32::from(ev.position.x), f32::from(ev.position.y));
        cx.stop_propagation();
        cx.refresh_windows();
    })
}

fn render_selectable_plain_text(
    text: &str,
    block_key: &str,
    leaf_id: &str,
    session_idx: usize,
    ord_start: usize,
    p: &ThemePalette,
    secondary: bool,
) -> gpui_kit::Div {
    selectable_plain_lines(
        text,
        block_key,
        leaf_id,
        block_key,
        session_idx,
        ord_start,
        p.c(&p.accent).alpha(0.38),
        if secondary { p.c(&p.text_secondary) } else { p.c(&p.text_primary) },
    )
}

struct InlineVarCodeLine {
    inner: crate::components::chat_interaction::SelectableText,
    logical_text: String,
    var_ranges: Vec<(Range<usize>, String)>,
    card_key: String,
    line_idx: usize,
    line_id: String,
    session_idx: usize,
    weak_app: gpui_kit::WeakEntity<PrimeAgentApp>,
}

struct InlineVarCodePrepaint {
    inner: Option<crate::components::chat_interaction::SelectablePrepaint>,
    layout: TextLayout,
    visible_bounds: Bounds<Pixels>,
    hovered_var: Option<(Range<usize>, String)>,
}

impl Element for InlineVarCodeLine {
    type RequestLayoutState = StyledText;
    type PrepaintState = InlineVarCodePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.inner.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let inner = self.inner.prepaint(None, inspector_id, bounds, state, window, cx);
        let layout = state.layout().clone();
        let visible_bounds = bounds.intersect(&window.content_mask().bounds);
        let hovered_var = var_range_at(window.mouse_position(), visible_bounds, &layout, &self.logical_text, &self.var_ranges);

        // Publish hover state + refresh tooltip/cursor only when the hovered token changed.
        let line_no = self.line_idx;
        let changed = CODE_VAR_HOVER_STATE.with(|s| {
            let new_key = hovered_var.as_ref().map(|(r, w)| (self.card_key.clone(), line_no, r.start, r.end, w.clone()));
            let mut cur = s.borrow_mut();
            if cur.as_ref().map(|(ck, ln, st, en, _)| (ck.clone(), *ln, *st, *en)) != new_key.as_ref().map(|(ck, ln, st, en, _)| (ck.clone(), *ln, *st, *en)) {
                *cur = new_key;
                true
            } else {
                false
            }
        });
        if hovered_var.is_some() {
            crate::components::code_vars::set_inline_hover_session(Some(self.session_idx));
        }
        let _ = changed;

        let mouse_down_pending = PENDING_CODE_VAR_CLICK.with(|s| s.borrow().is_some());
        if !mouse_down_pending {
            if let Some((r, var_name)) = hovered_var.as_ref() {
                let tip_text = crate::components::code_vars::hover_tooltip_text_with_app(cx, self.session_idx, var_name);
                crate::components::inline_var_tooltip::set_inline_var_tooltip(
                    self.card_key.clone(),
                    line_no,
                    r.start,
                    r.end,
                    var_name.clone(),
                    tip_text,
                    window,
                    cx,
                );
            } else {
                crate::components::inline_var_tooltip::clear_inline_var_tooltip();
            }
        }

        InlineVarCodePrepaint {
            inner: Some(inner),
            layout,
            visible_bounds,
            hovered_var,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Paint inner SelectableText normally; our mouse handlers use DispatchPhase::Capture so
        // they run BEFORE any SelectableText Bubble handler (which stops propagation on MouseUp).
        if let Some(mut inner_p) = prepaint.inner.take() {
            self.inner.paint(None, inspector_id, bounds, state, &mut inner_p, window, cx);
        }

        if prepaint.hovered_var.is_some() {
            window.set_window_cursor_style(CursorStyle::PointingHand);
        }

        let vb = prepaint.visible_bounds;
        let layout = prepaint.layout.clone();
        let logical_text = self.logical_text.clone();
        let var_ranges = self.var_ranges.clone();
        let line_id_down = self.line_id.clone();

        window.on_mouse_event(move |ev: &MouseDownEvent, phase, _win: &mut Window, _cx: &mut App| {
            if phase != DispatchPhase::Capture || ev.button != MouseButton::Left {
                return;
            }
            if vb.is_empty() || !vb.contains(&ev.position) {
                return;
            }
            if let Some((r, name)) = var_range_at(ev.position, vb, &layout, &logical_text, &var_ranges) {
                let lid = line_id_down.clone();
                PENDING_CODE_VAR_CLICK.with(|s| {
                    *s.borrow_mut() = Some((lid, r.start, r.end, name, ev.position));
                });
            } else {
                PENDING_CODE_VAR_CLICK.with(|s| {
                    let mut b = s.borrow_mut();
                    if b.as_ref().map(|t| t.0 == line_id_down).unwrap_or(true) {
                        b.take();
                    }
                });
            }
        });

        let layout_mv = prepaint.layout.clone();
        let logical_mv = self.logical_text.clone();
        let var_ranges_mv = self.var_ranges.clone();
        let card_key_mv = self.card_key.clone();
        let line_idx_mv = self.line_idx;
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, win: &mut Window, _cx: &mut App| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let hovered = var_range_at(ev.position, vb, &layout_mv, &logical_mv, &var_ranges_mv);
            if hovered.is_none() && !vb.contains(&ev.position) {
                return;
            }
            let ck_for_key = card_key_mv.clone();
            let ln_mv = line_idx_mv;
            let changed = CODE_VAR_HOVER_STATE.with(|s| {
                let new_k = hovered.as_ref().map(|(r, w)| (ck_for_key.clone(), ln_mv, r.start, r.end, w.clone()));
                let mut cur = s.borrow_mut();
                let same = match (cur.as_ref(), new_k.as_ref()) {
                    (Some((ck, ln, st, en, _)), Some((ck2, ln2, st2, en2, _))) => ck == ck2 && ln == ln2 && st == st2 && en == en2,
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    *cur = new_k;
                    true
                } else {
                    false
                }
            });
            if changed {
                win.refresh();
            }
        });

        let layout_up = prepaint.layout.clone();
        let logical_up = self.logical_text.clone();
        let var_ranges_up = self.var_ranges.clone();
        let line_id_up = self.line_id.clone();
        let weak_app = self.weak_app.clone();
        let session_idx_click = self.session_idx;
        window.on_mouse_event(move |ev: &MouseUpEvent, phase, win: &mut Window, cx: &mut App| {
            if phase != DispatchPhase::Capture || ev.button != MouseButton::Left {
                return;
            }
            // Only the line where the press started may consume this pending click.
            let pending = PENDING_CODE_VAR_CLICK.with(|s| {
                let owned = s.borrow().as_ref().map(|t| t.0 == line_id_up).unwrap_or(false);
                if owned { s.borrow_mut().take() } else { None }
            });
            let Some((_, st, en, name, down_pos)) = pending else { return; };
            let dx = f32::from(ev.position.x - down_pos.x);
            let dy = f32::from(ev.position.y - down_pos.y);
            if dx * dx + dy * dy >= 16.0 {
                return; // A real selection drag: let SelectableText finish and copy it.
            }
            if let Some((r, token_name)) = var_range_at(ev.position, vb, &layout_up, &logical_up, &var_ranges_up) {
                if r.start == st && r.end == en && token_name == name {
                    // Click (not drag) on an inline variable. Let propagation continue to the
                    // immediately-following SelectableText MouseUp handler so it releases pointer
                    // capture and clears ACTIVE_DRAG (it calls stop_propagation itself before the
                    // event can ever reach card-level handlers). We clear stale selection first.
                    crate::components::chat_interaction::clear_selection_public();
                    win.release_pointer();
                    let _ = weak_app.update(cx, |app, cx| {
                        crate::components::code_vars::focus_variable_in_inspect(app, session_idx_click, &token_name, cx);
                    });
                    win.refresh();
                }
            }
        });
    }
}

fn inline_interactive_code_line(
    line: &str,
    persistent_vars: &[String],
    session_idx: usize,
    card_key: &str,
    line_idx: usize,
    p: &ThemePalette,
    weak_app: gpui_kit::WeakEntity<PrimeAgentApp>,
) -> InlineVarCodeLine {
    let var_ranges = crate::components::code_vars::find_variable_ranges(line, persistent_vars);
    let line_text = if line.is_empty() { " ".to_string() } else { line.to_string() };
    let kw_col = p.c(&p.code_kw);
    let str_col = p.c(&p.code_str);
    let num_col = p.c(&p.code_num);
    let comment_col = p.c(&p.code_comment);
    let fn_col = p.c(&p.code_fn);
    let var_col = p.c(&p.agent_msg);
    let mut highlights = highlight_python_line(line, persistent_vars, kw_col, str_col, num_col, comment_col, var_col, fn_col);

    let q = crate::components::code_vars::chat_search_query_global();
    if !q.is_empty() {
        for r in crate::components::chat_search::find_text_match_ranges(&line_text, &q) {
            highlights.push((r, HighlightStyle { background_color: Some(p.c(&p.accent).alpha(0.3)), ..Default::default() }));
        }
    }
    let clean = crate::components::chat_interaction::merge_highlight_layers(vec![highlights]);
    let seg_id = format!("code-line:{}:{}", card_key, line_idx);
    let inner = crate::components::chat_interaction::SelectableText::new(
        &line_text, card_key, card_key, session_idx, None, p.c(&p.accent).alpha(0.38), clean,
    )
    .with_group_key(card_key.to_string())
    .with_segment_id(seg_id, line_idx)
    .with_logical_text(line);

    InlineVarCodeLine {
        inner,
        logical_text: line.to_string(),
        var_ranges,
        card_key: card_key.to_string(),
        line_idx,
        line_id: format!("code-line:{}:{}", card_key, line_idx),
        session_idx,
        weak_app,
    }
}

fn fnv_mix_bytes(hash: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *hash ^= *b as u64;
        *hash = hash.wrapping_mul(0x100000001b3);
    }
    *hash ^= 0xff;
    *hash = hash.wrapping_mul(0x100000001b3);
}

fn diff_card_hash(card_key: &str, c: &DiffProps) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    fnv_mix_bytes(&mut hash, card_key.as_bytes());
    fnv_mix_bytes(&mut hash, c.file.as_bytes());
    hash ^= (c.adds as u64).wrapping_mul(0x9e3779b97f4a7c15);
    hash = hash.wrapping_mul(0x100000001b3);
    hash ^= (c.dels as u64).wrapping_mul(0xbf58476d1ce4e5b9);
    hash = hash.wrapping_mul(0x100000001b3);
    hash ^= (c.lines.len() as u64).wrapping_mul(0x94d049bb133111eb);
    hash = hash.wrapping_mul(0x100000001b3);
    for (mark, content) in &c.lines {
        hash ^= *mark as u64;
        hash = hash.wrapping_mul(0x100000001b3);
        fnv_mix_bytes(&mut hash, content.as_bytes());
    }
    hash
}

pub(crate) fn diff_card_scroll_id(card_key: &str, c: &DiffProps) -> SharedString {
    SharedString::from(format!("diff-scroll-{:016x}", diff_card_hash(card_key, c)))
}

/// File diff card with 26px header, Copy button, and horizontally scrollable `+`/`-` gutter lines.
#[allow(dead_code)]
pub fn diff_card(p: &ThemePalette, c: &DiffProps) -> impl IntoElement {
    diff_card_with_key(p, "", c)
}

/// File diff card scoped by `card_key` so sibling diffs to the same file never share scroll state.
pub fn diff_card_with_key(p: &ThemePalette, card_key: &str, c: &DiffProps) -> impl IntoElement {
    let hash = diff_card_hash(card_key, c);
    let diff_copy_key = format!("diff-copy-{:016x}", hash);
    let diff_scroll_id = diff_card_scroll_id(card_key, c);
    let diff_vp_dbg = if card_key.is_empty() {
        diff_scroll_id.to_string()
    } else {
        format!("diff-scroll-vp-{}", card_key)
    };
    let diff_content_dbg = if card_key.is_empty() {
        format!("diff-scroll-content-{:016x}", hash)
    } else {
        format!("diff-scroll-content-{}", card_key)
    };

    let mut diff_text = String::new();
    let mut code_col = div()
        .debug_selector(move || diff_content_dbg.clone())
        .min_w_full()
        .font_family(MONO_FONT)
        .text_size(px(11.))
        .line_height(px(18.))
        .py(px(4.))
        .flex()
        .flex_col();

    for (mark, content) in &c.lines {
        let mark_ch = match *mark {
            '+' => '+',
            '-' => '-',
            _ => ' ',
        };
        if !diff_text.is_empty() {
            diff_text.push('\n');
        }
        diff_text.push(mark_ch);
        diff_text.push_str(content);

        let (row_bg, mark_col) = match mark_ch {
            '+' => (
                Some(p.c(&p.diff_add_bg)),
                p.c(&p.diff_add_text),
            ),
            '-' => (
                Some(p.c(&p.diff_del_bg)),
                p.c(&p.diff_del_text),
            ),
            _ => (None, p.c(&p.text_faint)),
        };

        let row_div = div()
            .min_w_full()
            .h(px(18.));

        let row_div = match row_bg {
            Some(c) => row_div.bg(c),
            None => row_div,
        };

        code_col = code_col.child(
            row_div
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .w(px(24.))
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(mark_col)
                        .child(mark_ch.to_string()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .pr(px(12.))
                        .whitespace_nowrap()
                        .text_color(p.c(&p.text_primary))
                        .child(if content.is_empty() {
                            " ".to_string()
                        } else {
                            content.clone()
                        }),
                ),
        );
    }

    let copied = card_recently_copied(&diff_copy_key);
    let copy_icon_name = if copied { "check" } else { "copy" };
    let copy_icon_col = if copied { p.c(&p.success) } else { p.c(&p.text_muted) };
    let copy_hover = p.c(&p.bg_hover);
    let copy_tip = if copied { "Copied" } else { "Copy diff" };
    let copy_key_click = diff_copy_key.clone();
    let mut copy_btn = div()
        .id(SharedString::from(diff_copy_key))
        .h(px(20.))
        .flex_shrink_0()
        .rounded(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(3.))
        .cursor_pointer()
        .hover(move |s| s.bg(copy_hover))
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(copy_tip).build(w, cx))
        .on_click(move |_ev, _w, cx: &mut App| {
            cx.stop_propagation();
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(diff_text.clone()));
            CARD_COPIED_AT.with(|m| m.borrow_mut().insert(copy_key_click.clone(), std::time::Instant::now()));
            let task_key = copy_key_click.clone();
            cx.spawn(async move |async_cx: &mut gpui_kit::AsyncApp| {
                async_cx
                    .background_executor()
                    .timer(std::time::Duration::from_millis(1550))
                    .await;
                async_cx.update(|app_cx: &mut App| {
                    CARD_COPIED_AT.with(|m| m.borrow_mut().remove(&task_key));
                    app_cx.refresh_windows();
                });
            })
            .detach();
            cx.refresh_windows();
        })
        .child(icon(copy_icon_name, 11.5, copy_icon_col));
    if copied {
        copy_btn = copy_btn
            .px(px(6.))
            .bg(p.c(&p.success).alpha(0.12))
            .child(
                div()
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(copy_icon_col)
                    .child("Copied"),
            );
    } else {
        copy_btn = copy_btn.w(px(22.));
    }

    let scroll_wrap = div()
        .id(diff_scroll_id)
        .debug_selector(move || diff_vp_dbg.clone())
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .overflow_x_scroll()
        .child(code_col.flex_shrink_0());

    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(6.))
        .bg(p.card_bg())
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .h(px(26.))
                .min_w_0()
                .px(px(10.))
                .border_b_1()
                .border_color(p.c(&p.border_subtle))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(icon("file-diff", 12.5, p.c(&p.text_muted)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .line_height(px(15.))
                        .text_color(p.c(&p.text_secondary))
                        .whitespace_nowrap()
                        .truncate()
                        .child(c.file.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .child(
                            div()
                                .text_color(p.c(&p.diff_add_text))
                                .child(format!("+{}", c.adds)),
                        )
                        .child(
                            div()
                                .text_color(p.c(&p.diff_del_text))
                                .child(format!("-{}", c.dels)),
                        )
                        .child(copy_btn),
                ),
        )
        .child(scroll_wrap)
}


#[cfg(test)]
mod inline_output_tests {
    use crate::components::rich_value::{analyze_stdout, OutputSegment};
    use super::{bash_command_summary, code_cell_code_summary, resolve_code_cell_open};

    #[test]
    fn bash_command_summary_extracts_commands_and_escapes() {
        assert_eq!(
            bash_command_summary(r#"bash("rg -rn \"foo\" src")"#).as_deref(),
            Some(r#"bash: rg -rn "foo" src"#)
        );
        assert_eq!(
            bash_command_summary("h = await bash(f'ls -la {dir}')").as_deref(),
            Some("bash: ls -la {dir}")
        );
        assert_eq!(
            bash_command_summary("out = bash('echo hello\\nworld')").as_deref(),
            Some("bash: echo hello world")
        );
        assert_eq!(bash_command_summary("my_bash_helper(1)\nprint(2)"), None);
        // Truncation to <= 80 chars inside `bash: ...` command portion
        let long = format!("bash(\"{}\")", "a".repeat(120));
        let s = bash_command_summary(&long).unwrap();
        assert!(s.starts_with("bash: "));
        assert_eq!(s.chars().count(), 6 + 80, "command summary truncated to 80 chars: {}", s);
    }

    #[test]
    fn code_cell_summary_handles_empty_code_with_output() {
        assert_eq!(
            code_cell_code_summary("", true, "ok"),
            "Executed Python cell (code not in snapshot)"
        );
        assert_eq!(
            code_cell_code_summary("# comment\n\ns = open(path).read()", false, "ok"),
            "s = open(path).read()"
        );
    }

    #[test]
    fn user_full_code_show_all_is_not_reset_by_default_collapse_prop() {
        let key = format!("test-full-code-persist-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        // Initial default collapsed
        let s0 = resolve_code_cell_open(&key, false, false);
        assert!(!s0.full_code);
        // User clicks "show all N lines": explicit full_code = true
        super::set_code_cell_code_open(&key, false, true, true);
        for _ in 0..5 {
            let s = resolve_code_cell_open(&key, false, false);
            assert!(s.code_open && s.full_code, "full_code must persist across renders once user expands all lines");
        }
        super::set_code_cell_code_open(&key, false, false, false);
        let s_after = resolve_code_cell_open(&key, false, false);
        assert!(!s_after.full_code && !s_after.code_open);
        super::CODE_CELL_SPLIT_OPEN.with(|m| { m.borrow_mut().remove(&key); });
    }

    #[test]
    fn bash_command_summary_handles_escaped_multibyte_utf8_without_panic() {
        let got = bash_command_summary(r#"bash(r"dir C:\中文\文档 🚀")"#);
        assert!(got.as_deref().unwrap_or("").contains("中文"), "got={:?}", got);
        let got2 = bash_command_summary("bash(\"echo \\中\\文\\🚀\")");
        assert!(got2.as_deref().unwrap_or("").contains("中文🚀"), "got2={:?}", got2);
    }

    #[test]
    fn resolve_code_cell_open_separates_modes_and_forces_explicit_expanded() {
        // Clean keys unique to this test
        let k1 = "test-cell-open-mode-collapsed-default";
        let st = resolve_code_cell_open(k1, false, false);
        assert!(!st.code_open && !st.output_open, "collapsed default starts as one line");

        let k2 = "test-cell-open-mode-expanded-default";
        let st2 = resolve_code_cell_open(k2, true, false);
        assert!(st2.code_open && !st2.output_open, "expanded default starts with code open only");

        // Explicit global expansion (c.expanded == true) forces both sections open.
        let st3 = resolve_code_cell_open(k1, false, true);
        assert!(st3.code_open && st3.output_open);
        let st4 = resolve_code_cell_open(k1, false, false);
        assert!(st4.code_open && st4.output_open, "after c.expanded clears, state persists cleanly");
    }

    #[test]
    fn diff_card_scroll_ids_do_not_collide_for_same_file_and_line_count() {
        use super::{diff_card_scroll_id, DiffProps};
        let a = DiffProps {
            file: "src/main.rs".into(),
            adds: 1,
            dels: 1,
            lines: vec![('-', "old a".into()), ('+', "new a".into())],
        };
        let b = DiffProps {
            file: "src/main.rs".into(),
            adds: 1,
            dels: 1,
            lines: vec![('-', "old b".into()), ('+', "new b".into())],
        };
        assert_ne!(
            diff_card_scroll_id("leaf:0", &a),
            diff_card_scroll_id("leaf:1", &a),
            "different card keys on identical diffs must not share scroll IDs"
        );
        assert_ne!(
            diff_card_scroll_id("", &a),
            diff_card_scroll_id("", &b),
            "same file + same line count with different content must not share scroll IDs"
        );
    }

    #[test]
    fn stdout_plain_text_has_no_wrap_arrow_glyph_or_corner_icon() {
        // Source-level guard: code_cell_card must never render the old corner-down-left icon per stdout line.
        let src = include_str!("cards.rs");
        let fn_start = src.find("pub fn code_cell_card(").unwrap();
        let fn_end = src.find("pub fn diff_card(").unwrap();
        let body = &src[fn_start..fn_end];
        assert!(!body.contains("corner-down-left"), "stdout rows must not prepend corner-down-left arrows");
        assert!(!body.contains("\u{21b5}"), "stdout must not contain unicode wrap glyph");

        // Render helper text is plain selectable lines without injected glyphs.
        let sample = "plain output line 1\n中文行 2\n".to_string();
        assert!(!sample.contains('\u{21b5}'));
    }

    #[test]
    fn two_prints_segments_alternate_and_never_repeat_text() {
        let out = "alpha\n{'k': 1, 'v': 2}\nbeta text 中文\ngamma\n{'m': [1, 2, 3], 'n': 's'}\nomega";
        let a = analyze_stdout(out);
        let kinds: Vec<&str> = a.segments.iter().map(|s| match s {
            OutputSegment::Text(_) => "T",
            OutputSegment::Rich { .. } => "R",
        }).collect();
        assert_eq!(kinds, vec!["T", "R", "T", "R", "T"]);
        let recon: String = a.segments.iter().map(|s| match s {
            OutputSegment::Text(t) => t.as_str(),
            OutputSegment::Rich { raw_text, .. } => raw_text.as_str(),
        }).collect();
        assert_eq!(recon, out, "each stdout piece appears exactly once");
        // UTF-8 Chinese boundaries intact
        assert!(out.contains("beta text 中文"));
    }

    #[cfg(all(feature = "test-support"))]
    mod gpui_inline_tests {
        use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block, VarNode};
        use crate::state::PrimeAgentApp;
        use gpui_kit::{px, point, size, MouseButton, Modifiers, TestAppContext};

        #[gpui_kit::test]
        fn code_cell_inline_var_click_and_stdout_segments_render(cx: &mut TestAppContext) {
            cx.update(|cx: &mut gpui_kit::App| {
                crate::load_fonts_for_test(cx);
                crate::register_test_assets(cx);
                gpui_kit::init(cx);
            });
            let (app_ent, wcx) = cx.add_window_view(|w, cx| {
                w.activate_window();
                PrimeAgentApp::new(w, cx)
            });
            crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

            let real_card_key_slot = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
            let rcks = real_card_key_slot.clone();
            wcx.update(|_w, cx| {
                app_ent.update(cx, |a, cx| {
                    let mut s = AgentSessionData::new_pending("root", "C:\\test-work");
                    s.role = AgentRole::Root;
                    s.status = AgentStatus::Idle;
                    // Use actual rendered leaf id from bundle so card_key matches.
                    fn first_conv(n: &crate::state::TileNode) -> String {
                        match n {
                            crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => id.clone(),
                            crate::state::TileNode::Leaf { .. } => String::new(),
                            crate::state::TileNode::Split { first, second, .. } => {
                                let l = first_conv(first);
                                if !l.is_empty() { l } else { first_conv(second) }
                            }
                        }
                    }
                    let lid = first_conv(&a.bundle.trees[a.preset_idx]);
                    let real_card_key = crate::layout::block_ui_state_key("s0", &lid, 0);
                    let bkey = real_card_key.clone();
                    *rcks.borrow_mut() = real_card_key.clone();
                    s.blocks = vec![Block::CodeCell {
                        code: "import pathlib\np = pathlib.Path('.')\nprint('done')".to_string(),
                        status: "ok".to_string(),
                        duration: "1ms".to_string(),
                        result: "".to_string(),
                        stdout: "first\n{'a': 1}\nmiddle 中文\n{'b': 2}\nlast".to_string(),
                        stderr: "".to_string(),
                        internal_tools: Vec::new(),
                        persistent_vars: vec!["pathlib".to_string(), "p".to_string()],
                    }];
                    s.vars = vec![VarNode {
                        name: "p".to_string(), type_name: "PosixPath".to_string(), preview: "Path('.')".to_string(),
                        children: Vec::new(), size_hint: String::new(), dirty_kind: None,
                    }];
                    let _ = bkey;
                    a.sessions = vec![s];
                    a.focus_agent_idx = 0;
                    a.expanded_blocks.insert(card_key_for_leaf(&lid, 0));
                    cx.notify();
                });
            });
            for _ in 0..4 {
                wcx.update(|w, cx| crate::test_redraw(w, cx));
                wcx.run_until_parked();
            }
            wcx.simulate_resize(size(px(900.), px(900.)));
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();

            let found_ck = real_card_key_slot.borrow().clone();
            let line_b = wcx.debug_bounds(Box::leak(format!("code-line-sel-{}-2", found_ck).into_boxed_str()));
            assert!(line_b.is_some(), "expected code line 2 debug bounds for {}", found_ck);
            let lb = line_b.unwrap();
            let san = |s: &str| -> String { s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect() };
            let san_ck = san(&found_ck);
            assert!(wcx.debug_bounds(Box::leak(format!("rv-mode-debug-cell-stdout-{}-seg1-structured", san_ck).into_boxed_str())).is_some(), "first dict renders as its own Structured component");
            assert!(wcx.debug_bounds(Box::leak(format!("rv-mode-debug-cell-stdout-{}-seg3-structured", san_ck).into_boxed_str())).is_some(), "second dict renders as its own Structured component");

            // Click 'p' at start of line 2 (`p = pathlib.Path('.')`) (`p = pathlib.Path('.')`)
            let click_pos = point(lb.origin.x + px(3.0), lb.origin.y + lb.size.height / 2.0);
            wcx.simulate_mouse_move(click_pos, None, Modifiers::default());
            wcx.run_until_parked();
            wcx.simulate_mouse_down(click_pos, MouseButton::Left, Modifiers::default());
            wcx.run_until_parked();
            wcx.simulate_mouse_up(click_pos, MouseButton::Left, Modifiers::default());
            wcx.run_until_parked();
            wcx.update(|_w, cx| {
                app_ent.update(cx, |a, _cx| {

                    assert_eq!(a.inspect_state.selected_var.as_deref(), Some("p"), "clicking inline variable p selects it in Inspect");
                    assert!(a.inspect_state.target_agent_idx == Some(0));
                });
            });
            let _ = found_ck;
        }

        #[gpui_kit::test]
        fn code_cell_two_mode_collapse_and_expand_interaction(cx: &mut TestAppContext) {
            use crate::components::code_display_prefs::set_test_code_expanded_default;
            use crate::components::cards::resolve_code_cell_open;
            cx.update(|cx: &mut gpui_kit::App| {
                crate::load_fonts_for_test(cx);
                crate::register_test_assets(cx);
                gpui_kit::init(cx);
            });

            // --- Mode 1: code_expanded_by_default() == false ---
            set_test_code_expanded_default(Some(false));
            let (app_ent, wcx) = cx.add_window_view(|w, cx| {
                w.activate_window();
                PrimeAgentApp::new(w, cx)
            });
            crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

            let ck_slot = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
            let ck_slot_c = ck_slot.clone();
            wcx.update(|_w, cx| {
                app_ent.update(cx, |a, cx| {
                    let mut s = AgentSessionData::new_pending("root", "C:\\test-work");
                    s.role = AgentRole::Root;
                    s.status = AgentStatus::Idle;
                    s.blocks = vec![Block::CodeCell {
                        code: "out = bash(\"rg -rn foo src\")\nprint(out)".to_string(),
                        status: "ok".to_string(),
                        duration: "0.36s".to_string(),
                        result: "".to_string(),
                        stdout: "13092".to_string(),
                        stderr: "".to_string(),
                        internal_tools: Vec::new(),
                        persistent_vars: Vec::new(),
                    }];
                    a.sessions = vec![s];
                    a.focus_agent_idx = 0;
                    a.verbosity = crate::components::verbosity::Verbosity::Details;
                    a.expanded_blocks.clear();
                    cx.notify();
                });
            });
            for _ in 0..4 {
                wcx.update(|w, cx| crate::test_redraw(w, cx));
                wcx.run_until_parked();
            }
            wcx.simulate_resize(size(px(1000.), px(900.)));
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();

            // Find card_key by probing bar selectors via known session leaf id
            let leaf_id: String = wcx.update(|_w, cx| app_ent.read_with(cx, |a, _| {
                fn first_conv(n: &crate::state::TileNode) -> String {
                    match n {
                        crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => id.clone(),
                        crate::state::TileNode::Leaf { .. } => String::new(),
                        crate::state::TileNode::Split { first, second, .. } => {
                            let l = first_conv(first);
                            if !l.is_empty() { l } else { first_conv(second) }
                        }
                    }
                }
                first_conv(&a.bundle.trees[a.preset_idx])
            }));
            let ck = crate::layout::block_ui_state_key("s0", &leaf_id, 0);
            *ck_slot_c.borrow_mut() = ck.clone();

            let bar_sel: &'static str = Box::leak(format!("code-bar-debug-{}", ck).into_boxed_str());
            let line1_sel: &'static str = Box::leak(format!("code-line-sel-{}-1", ck).into_boxed_str());
            assert!(wcx.debug_bounds(bar_sel).is_some(), "collapsed-mode bar must render");
            assert!(wcx.debug_bounds(line1_sel).is_none(), "Mode 1 must start with code hidden (one compact line)");
            assert!(wcx.debug_bounds(Box::leak(format!("code-receipt-debug-{}", ck).into_boxed_str())).is_none(), "Mode 1 must render ONLY the one header line, no extra receipt row");

            // Click the bar -> expands BOTH code and output
            let bb = wcx.debug_bounds(bar_sel).unwrap();
            let click = point(bb.origin.x + px(200.0), bb.origin.y + bb.size.height / 2.0);
            wcx.simulate_mouse_move(click, None, Modifiers::default());
            wcx.run_until_parked();
            wcx.simulate_mouse_down(click, MouseButton::Left, Modifiers::default());
            wcx.run_until_parked();
            wcx.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
            for _ in 0..3 {
                wcx.run_until_parked();
                wcx.update(|w, cx| crate::test_redraw(w, cx));
            }
            assert!(wcx.debug_bounds(line1_sel).is_some(), "click in Mode 1 expands code block");
            let st_after1 = resolve_code_cell_open(&ck, false, false);
            assert!(st_after1.code_open && st_after1.output_open, "Mode 1 click opens both code and output state");

            // --- Mode 2: code_expanded_by_default() == true ---
            set_test_code_expanded_default(Some(true));
            wcx.update(|_w, cx| {
                app_ent.update(cx, |a, cx| {
                    a.sessions[0].blocks = vec![Block::CodeCell {
                        code: "x = 1\ny = 2".to_string(),
                        status: "ok".to_string(),
                        duration: "1ms".to_string(),
                        result: "".to_string(),
                        stdout: "ok-out".to_string(),
                        stderr: "".to_string(),
                        internal_tools: Vec::new(),
                        persistent_vars: Vec::new(),
                    }];
                    a.expanded_blocks.clear();
                    cx.notify();
                });
            });
            for _ in 0..4 {
                wcx.update(|w, cx| crate::test_redraw(w, cx));
                wcx.run_until_parked();
            }
            // Key in layout is leaf:0 again; find its bar
            let ck2_real = ck.clone();
            let line2_sel: &'static str = Box::leak(format!("code-line-sel-{}-1", ck2_real).into_boxed_str());
            assert!(wcx.debug_bounds(line2_sel).is_some(), "Mode 2 starts with code open");

            // Click bar to collapse code (output also closes, leaving single receipt row)
            let bb2 = wcx.debug_bounds(bar_sel).unwrap();
            let c2 = point(bb2.origin.x + px(200.0), bb2.origin.y + bb2.size.height / 2.0);
            wcx.simulate_mouse_down(c2, MouseButton::Left, Modifiers::default());
            wcx.simulate_mouse_up(c2, MouseButton::Left, Modifiers::default());
            for _ in 0..3 {
                wcx.run_until_parked();
                wcx.update(|w, cx| crate::test_redraw(w, cx));
            }
            assert!(wcx.debug_bounds(line2_sel).is_none(), "Mode 2 click collapses code to one line");
            let rc_sel: &'static str = Box::leak(format!("code-receipt-debug-{}", ck2_real).into_boxed_str());
            assert!(wcx.debug_bounds(rc_sel).is_some(), "Mode 2 collapsed row renders receipt row");

            // Click collapsed receipt row -> expands OUTPUT (and per spec output opens; code stays closed or per row design)
            let rb = wcx.debug_bounds(rc_sel).unwrap();
            let rpos = point(rb.origin.x + rb.size.width - px(30.0), rb.origin.y + rb.size.height / 2.0);
            wcx.simulate_mouse_move(rpos, None, Modifiers::default());
            wcx.run_until_parked();
            wcx.simulate_mouse_down(rpos, MouseButton::Left, Modifiers::default());
            wcx.simulate_mouse_up(rpos, MouseButton::Left, Modifiers::default());
            for _ in 0..3 {
                wcx.run_until_parked();
                wcx.update(|w, cx| crate::test_redraw(w, cx));
            }
            let out_state = resolve_code_cell_open(&ck2_real, true, false);
            assert!(out_state.output_open, "Mode 2 collapsed row click opens output");

            set_test_code_expanded_default(None);
        }

        fn card_key_for_leaf(lid: &str, idx: usize) -> String {
            crate::layout::block_ui_state_key("s0", lid, idx)
        }
    }

}


#[cfg(test)]
mod card_perf_stress_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn stress_10k_chinese_stdout_brief_and_summary_fast_and_bounded() {
        let stdout: String = (0..10_000)
            .map(|i| format!("第 {} 行 中文输出 含特殊字符 {} \n", i, "{}[]'".repeat(8)))
            .collect();
        let t0 = Instant::now();
        let b1 = code_cell_output_brief(&stdout, "", "", "ok");
        let b2 = code_cell_output_brief(&stdout, "", "", "ok");
        let s1 = code_cell_receipt_preview(&stdout, "", "", "ok");
        let s2 = code_cell_receipt_preview(&stdout, "", "", "ok");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("[stress-cards] 10k CJK stdout brief/receipt x2 total: {:.2} ms; brief='{}' receipt='{}'", ms, b1, s1);
        assert_eq!(b1, b2);
        assert_eq!(s1, s2);
        assert!(b1.chars().count() <= 60);
        assert!(s1.chars().count() <= 100);
        assert!(ms < 500.0, "brief/receipt summary took too long: {:.2} ms", ms);
    }

    #[test]
    fn collapsed_code_cell_card_source_never_builds_code_rows_unconditionally() {
        // Source guard: code section construction must sit inside `if code_open && has_code`.
        let src = include_str!("cards.rs");
        assert!(src.contains("let code_section: Option<gpui_kit::Div> = if code_open && has_code {"),
            "code rows must only be constructed when code_open && has_code");
    }

    #[cfg(feature = "test-support")]
    mod gpui_card_perf {
        use super::*;
        use crate::state::PrimeAgentApp;
        use gpui_kit::{div, px, size, TestAppContext, VisualTestContext};

        struct CardProbe {
            app_ent: gpui_kit::Entity<PrimeAgentApp>,
            props: CodeCellProps,
        }

        impl gpui_kit::Render for CardProbe {
            fn render(&mut self, _: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
                let app_ent = self.app_ent.clone();
                let props = self.props.clone();
                app_ent.update(cx, |_app, acx| {
                    let p = crate::ThemeRegistry::preset_list(acx).into_iter().next().expect("bundled theme preset");
                    div().w(px(900.)).p(px(8.)).child(code_cell_card(&p, &props, acx)).into_any_element()
                })
            }
        }

        #[gpui_kit::test]
        fn collapsed_code_card_with_10k_cjk_stdout_renders_no_code_lines(cx: &mut TestAppContext) {
            cx.update(|app_cx: &mut gpui_kit::App| {
                crate::load_fonts_for_test(app_cx);
                crate::register_test_assets(app_cx);
                gpui_kit::init(app_cx);
            });
            crate::components::code_display_prefs::set_test_code_expanded_default(Some(false));
            let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
            let stdout: String = (0..10_000).map(|i| format!("stdout 第 {} 行 中文测试数据\n", i)).collect();
            let ck = "card-perf-stress-10k".to_string();
            super::super::CODE_CELL_SPLIT_OPEN.with(|m| m.borrow_mut().remove(&ck));
            let props = CodeCellProps {
                card_key: ck.clone(),
                code: (0..500).map(|i| format!("print('line {}')\n", i)).collect(),
                status: "ok".into(),
                duration: "1ms".into(),
                stdout,
                result: String::new(),
                stderr: String::new(),
                persistent_vars: Vec::new(),
                session_idx: 0,
                expanded: false,
            };
            let h = cx.add_window(|_w, _cx| CardProbe { app_ent: app_ent.clone(), props });
            let mut wcx = VisualTestContext::from_window(h.into(), cx);
            wcx.simulate_resize(size(px(900.), px(600.)));
            wcx.run_until_parked();

            // Collapsed card: code container and individual code line selectors must NOT exist in DOM.
            let code_body_dbg = format!("code-body-{}", ck);
            assert!(wcx.debug_bounds(Box::leak(code_body_dbg.clone().into_boxed_str())).is_none(), "collapsed card must not render code body");
            for i in 1..8 {
                let sel = format!("code-line-sel-{}-{}", ck, i);
                assert!(wcx.debug_bounds(Box::leak(sel.clone().into_boxed_str())).is_none(), "collapsed card must not render code line {}", i);
            }
            // DOM nodes for code lines = 0 (<= 3 required).
            crate::components::code_display_prefs::set_test_code_expanded_default(None);
        }
    }
}
