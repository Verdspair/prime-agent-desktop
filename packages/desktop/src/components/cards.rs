use gpui_kit::{
    div, px, FontStyle, FontWeight, HighlightStyle, Hsla, IntoElement, MouseButton, SharedString, StyledText,
    UnderlineStyle,
};
use gpui_kit::prelude::*;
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
pub fn user_card(p: &ThemePalette, text: &str) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(4.))
        .bg(p.c(&p.bg_card))
        .py(px(8.))
        .px(px(12.))
        .flex()
        .flex_row()
        .gap(px(12.))
        .child(
            div()
                .w(px(p.accent_bar_width()))
                .self_stretch()
                .flex_shrink_0()
                .rounded_full()
                .bg(p.accent_bar_or(p.c(&p.border_strong))),
        )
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
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    use crate::components::chat_interaction::SelectableText;
    let sel_bg = p.c(&p.accent).alpha(0.38);
    let seg = SelectableText::new(
        if text.is_empty() { " " } else { text },
        block_key,
        block_key,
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
        .rounded(px(4.))
        .bg(p.c(&p.bg_card))
        .py(px(8.))
        .px(px(12.))
        .flex()
        .flex_row()
        .gap(px(12.))
        .child(
            div()
                .w(px(p.accent_bar_width()))
                .self_stretch()
                .flex_shrink_0()
                .rounded_full()
                .bg(p.accent_bar_or(p.c(&p.border_strong))),
        )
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
                    let key_ctx = block_key.to_string();
                    let text_ctx = text.to_string();
                    move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
                        crate::components::chat_interaction::open_context_menu_for_block(&key_ctx, &key_ctx, &text_ctx, f32::from(ev.position.x), f32::from(ev.position.y), agent_idx, None);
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
    .on_click(cx.listener(move |this, _, _, cx| {
        cx.stop_propagation();
        this.open_agent_beside(peer_idx, cx);
    }));

    let header = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(7.))
        .child(icon(dir_icon, 13., role_color))
        .child(
            div()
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

    div()
        .id(SharedString::from(format!("am-card-{}", card_key)))
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(5.))
        .bg(p.c(&p.bg_card))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle_block(&toggle_key, cx);
        }))
        .flex()
        .flex_row()
        .child(
            div()
                .w(px(p.accent_bar_width()))
                .self_stretch()
                .flex_shrink_0()
                .bg(p.accent_bar_or(role_color)),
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

thread_local! {
    static CODE_CELL_OPEN_OVERRIDES: std::cell::RefCell<std::collections::HashMap<String, bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

pub(crate) fn code_cell_is_expanded(card_key: &str, default_open: bool) -> bool {
    CODE_CELL_OPEN_OVERRIDES.with(|m| m.borrow().get(card_key).copied()).unwrap_or(default_open)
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
    let meaningful: Vec<&str> = pick
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| {
            // Drop stale kernel-startup progress lines from partial updates (e.g. `Starting Python kernel...`).
            !l.contains("Starting Python kernel") && !l.starts_with("Running... Starting")
        })
        .collect();
    if meaningful.is_empty() {
        return String::new();
    }
    crate::components::rich_value::summarize_preview(&meaningful.join(" "), 80)
}

/// Refined Python execution cell. No Jupyter `In`/`Out` labels.
/// Outer card has no click handler so selecting code never toggles expansion;
/// only the 28px header bar (and non-button header space) toggles the card.
pub fn code_cell_card(
    p: &ThemePalette,
    c: &CodeCellProps,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> impl IntoElement {
    let card_key = c.card_key.clone();
    let toggle_key = card_key.clone();
    let default_open_prop = c.expanded;
    let is_expanded = code_cell_is_expanded(&card_key, default_open_prop);

    let chevron = if is_expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };

    let (status_icon, status_color) = match c.status.as_str() {
        "ok" => ("check", p.c(&p.success)),
        "running" => ("clock", p.c(&p.running)),
        "error" => ("x", p.c(&p.error)),
        _ => ("circle", p.c(&p.text_faint)),
    };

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
        .border_b_1()
        .border_color(p.c(&p.border_subtle))
        .on_click(cx.listener(move |this, _, _, cx| {
            let cur = CODE_CELL_OPEN_OVERRIDES.with(|m| m.borrow().get(&toggle_key).copied()).unwrap_or(default_open_prop);
            let next = !cur;
            CODE_CELL_OPEN_OVERRIDES.with(|m| { m.borrow_mut().insert(toggle_key.clone(), next); });
            let in_set = this.expanded_blocks.contains(&toggle_key);
            if next != in_set { this.toggle_block(&toggle_key, cx); }
            cx.notify();
        }))
        .child(icon(chevron, 12., p.c(&p.text_muted)))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .line_height(px(14.))
                .text_color(p.c(&p.text_muted))
                .child("Python"),
        );

    // Persistent kernel variable badges (up to first 4)
    if !c.persistent_vars.is_empty() {
        let mut badges = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(4.));
        for (vi, v) in c.persistent_vars.iter().take(6).enumerate() {
            let vname = v.clone();
            let vname2 = v.clone();
            let ck = card_key.clone();
            let session_idx = c.session_idx;
            badges = badges.child(
                div()
                    .id(SharedString::from(format!("code-pill-{}-{}", card_key, vi)))
                    .cursor_pointer()
                    .h(px(17.))
                    .px(px(5.))
                    .max_w(px(140.))
                    .flex()
                    .items_center()
                    .rounded(px(3.))
                    .bg(p.c(&p.bg_card))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .hover(|s| s.bg(p.c(&p.bg_hover)).border_color(p.c(&p.text_muted)))
                    .text_size(px(10.))
                    .line_height(px(14.))
                    .font_family(MONO_FONT)
                    .text_color(p.c(&p.agent_msg))
                    .truncate()
                    .tooltip({
                        let vn_tt = v.clone();
                        move |w, cx| {
                            let tip_text = crate::components::code_vars::peek_snapshot_value_text(&vn_tt);
                            gpui_kit::component::tooltip::Tooltip::new(tip_text).build(w, cx)
                        }
                    })
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        cx.stop_propagation();
                        let already = crate::components::code_vars::active_peek()
                            .map(|pk| pk.card_key == ck && pk.var_name == vname2).unwrap_or(false);
                        if already {
                            crate::components::code_vars::close_variable_peek();
                        } else {
                            crate::components::code_vars::set_active_peek(Some(crate::components::code_vars::VariablePeekState {
                                card_key: ck.clone(), var_name: vname.clone(), session_idx: session_idx,
                            }));
                        }
                        this.request_inspect_detail_for(session_idx, vname.clone(), cx);
                        cx.notify();
                    }))
                    .child(v.clone()),
            );
        }
        toolbar = toolbar.child(badges);
    } else {
        toolbar = toolbar.child(div().flex_1().min_w(px(4.)));
    }

    toolbar = toolbar
        .child(
            div()
                .flex_shrink_0()
                .font_family(MONO_FONT)
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(p.c(&p.text_faint))
                .child(c.duration.clone()),
        )
        .child(icon(status_icon, 12., status_color));

    // Code body with fold thresholds
    let trimmed_code = c.code.trim_end_matches(['\n', '\r']);
    let all_lines: Vec<String> = if trimmed_code.is_empty() {
        vec![String::new()]
    } else {
        trimmed_code.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).to_string()).collect()
    };
    let total = all_lines.len();

    enum RowItem {
        Line(String),
        Ellipsis,
    }

    let rows: Vec<RowItem> = if is_expanded || total <= 24 {
        all_lines.iter().cloned().map(RowItem::Line).collect()
    } else if total <= 80 {
        let mut v = Vec::with_capacity(12);
        for l in all_lines.iter().take(8) {
            v.push(RowItem::Line(l.clone()));
        }
        v.push(RowItem::Ellipsis);
        for l in all_lines.iter().skip(total - 3) {
            v.push(RowItem::Line(l.clone()));
        }
        v
    } else {
        let mut v = Vec::with_capacity(7);
        for l in all_lines.iter().take(6) {
            v.push(RowItem::Line(l.clone()));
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
                    div().debug_selector(move || line_sel_key.clone()).w_full().h(px(18.)).min_w_0().overflow_hidden().whitespace_nowrap()
                        .cursor_text()
                        .text_size(px(11.5)).font_family(MONO_FONT)
                        .child(crate::components::chat_interaction::python_code_line_selectable(
                            &l,
                            &c.persistent_vars,
                            c.session_idx,
                            &card_key,
                            code_row_idx,
                            p.c(&p.accent).alpha(0.38),
                            &crate::components::code_vars::chat_search_query_global(),
                            (p.c(&p.code_kw), p.c(&p.code_str), p.c(&p.code_num), p.c(&p.code_comment), p.c(&p.code_fn)),
                            p,
                        )),
                );
            }
            RowItem::Ellipsis => {
                code_col = code_col.child(
                    div()
                        .w_full()
                        .h(px(18.))
                        .overflow_hidden()
                        .text_color(p.c(&p.text_faint))
                        .child("..."),
                );
            }
        }
    }

    // Build card shell (no on_click on outer card or code area)
    let mut card = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(5.))
        .bg(p.c(&p.code_bg))
        .border_1()
        .border_color(p.c(&p.border_subtle))
        .flex()
        .flex_col()
        .child(toolbar)
        .child(code_col);

    // Receipt / output footer
    if is_expanded {
        let mut out_col = div()
            .w_full()
            .min_w_0()
            .max_h(px(520.))
            .overflow_hidden()
            .flex_shrink_0()
            .border_t_1()
            .border_color(p.c(&p.border_subtle))
            .px(px(12.))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(6.));

        let cleaned_stdout = if c.status == "running" {
            c.stdout.lines()
                .filter(|l| !l.trim().contains("Starting Python kernel") && !l.trim().starts_with("Running... Starting"))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            c.stdout.clone()
        };
        let stdout_ref = cleaned_stdout.as_str();
        let has_stdout = !stdout_ref.trim().is_empty();
        let has_result = !c.result.trim().is_empty();
        let has_stderr = !c.stderr.trim().is_empty();

        if has_stdout {
            let a_stdout = crate::components::rich_value::analyze_stdout(stdout_ref);
            if a_stdout.is_pure_structure {
                if let Some(struct_val) = a_stdout.structured.as_ref() {
                    let rv_state = crate::components::rich_value::RichViewState::new(format!("cell-stdout-{}", card_key));
                    out_col = out_col.child(crate::components::rich_value::render_rich_value(struct_val, &rv_state, cx));
                }
            } else {
            let mut stdout_col = div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .line_height(px(17.))
                .text_color(p.c(&p.text_secondary));
            for line in stdout_ref.trim_end_matches('\n').split('\n') {
                stdout_col = stdout_col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(14.))
                                .flex_shrink_0()
                                .flex()
                                .pt(px(3.))
                                .child(icon("corner-down-left", 10., p.c(&p.text_faint))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .w_full()
                                .child(if line.is_empty() { " ".to_string() } else { line.to_string() }),
                        ),
                );
            }
            out_col = out_col.child(stdout_col);
            }
        }

        if has_result {
            let rv = crate::components::rich_value::RichValue::from_text_repr(&c.result);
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
                    .child(div().w_full().text_color(p.c(&p.text_primary)).child(c.result.clone()));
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
                            .child(c.stderr.trim_end_matches('\n').to_string()),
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
    } else {
        // Compact single-line execution receipt when collapsed (never multi-line or overflowing code area).
        let preview_text = code_cell_receipt_preview(&c.stdout, &c.result, &c.stderr, &c.status);
        let mut receipt = div()
            .w_full()
            .min_w_0()
            .h(px(24.))
            .flex_shrink_0()
            .px(px(12.))
            .border_t_1()
            .border_color(p.c(&p.border_subtle))
            .flex()
            .items_center()
            .gap(px(8.))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(10.5))
            .text_color(p.c(&p.text_muted));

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
        }

        if !preview_text.is_empty() {
            receipt = receipt.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(16.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font_family(MONO_FONT)
                    .text_color(if c.status == "error" {
                        p.c(&p.diff_del_text)
                    } else {
                        p.c(&p.text_muted)
                    })
                    .child(preview_text),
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

/// File diff card with 26px header and `+`/`-` gutter lines.
pub fn diff_card(p: &ThemePalette, c: &DiffProps) -> impl IntoElement {
    let mut code_col = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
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
            .w_full()
            .h(px(18.))
            .min_w_0()
            .overflow_hidden();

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
                        .flex_1()
                        .min_w_0()
                        .w_full()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_color(p.c(&p.text_primary))
                        .child(if content.is_empty() {
                            " ".to_string()
                        } else {
                            content.clone()
                        }),
                ),
        );
    }

    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .rounded(px(5.))
        .bg(p.c(&p.bg_card))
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
                        ),
                ),
        )
        .child(code_col)
}

