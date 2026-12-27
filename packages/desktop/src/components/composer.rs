use std::cell::{Cell, RefCell};

use gpui_kit::{
    prelude::*,
    AnyElement, Context, Entity, FontWeight, SharedString, Window, div, px, transparent_black,
};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::input::{
    Enter, Escape, MoveDown, MoveUp, Textarea, TextareaState,
};

pub use crate::components::types::ComposerProps;
// Main app can subscribe via `gpui_kit::component::input::InputEvent` on `state.input`.

use crate::components::slash_catalog::SlashCommandItem;
use crate::icons::icon;
use crate::theme::ThemePalette;

// Re-export so callers can reference `composer::ComposerProps` as well as `types::ComposerProps`.


const FONT_MONO: &str = "Maple Mono NF CN";
const SLASH_PAGE_SIZE: usize = 10;

thread_local! {
    pub static MODEL_DROPDOWN_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MODEL_RENDER_CACHE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static RENDERING_COMPOSER_LEAF: RefCell<Option<(String, usize)>> = const { RefCell::new(None) };
    static MODEL_DROPDOWN_LEAF: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Record which pane leaf is currently rendering a composer (for per-pane dropdown & session targeting).
pub fn set_rendering_composer_target(leaf_id: &str, agent_idx: usize) {
    RENDERING_COMPOSER_LEAF.with(|l| *l.borrow_mut() = Some((leaf_id.to_string(), agent_idx)));
}

pub fn is_model_dropdown_owner(leaf_id: &str) -> bool {
    MODEL_DROPDOWN_LEAF.with(|l| l.borrow().as_deref() == Some(leaf_id))
}

pub fn has_model_dropdown_owner() -> bool {
    MODEL_DROPDOWN_LEAF.with(|l| l.borrow().is_some())
}

pub fn clear_model_dropdown_state() {
    MODEL_DROPDOWN_OPEN.with(|o| o.set(false));
    MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = None);
}

fn focus_composer_session(this: &mut crate::state::PrimeAgentApp, cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>) {
    if let Some((leaf_id, agent_idx)) = RENDERING_COMPOSER_LEAF.with(|l| l.borrow().clone()) {
        if agent_idx < this.sessions.len() && this.focus_agent_idx != agent_idx {
            this.bind_leaf_agent(&leaf_id, agent_idx, cx);
        }
    }
}

/// Called by layout render (outside entity borrow) to mirror real catalog data into composer.
pub fn sync_composer_render_cache(available_models: &[String], model_dropdown_open: bool) {
    MODEL_RENDER_CACHE.with(|c| {
        *c.borrow_mut() = available_models.to_vec();
    });
    MODEL_DROPDOWN_OPEN.with(|open| open.set(model_dropdown_open));
}

const THINKING_LEVELS: [&str; 4] = ["low", "high", "xhigh", "max"];

#[derive(Clone)]
struct SlashEntry {
    name: String,
    description: String,
    hint: String,
}

/// Persistent composer state owned by `PrimeAgentApp`.
pub struct ComposerState {
    /// Public textarea entity so the main app can subscribe to `InputEvent` (Enter, Change, etc.).
    pub input: Entity<TextareaState>,
    /// Currently highlighted item in the Slash completion menu.
    pub menu_selected: usize,
    /// Whether the Slash completion menu is open on the latest render.
    pub menu_open: Cell<bool>,
    /// Input text for which the user explicitly pressed Escape to dismiss the menu.
    menu_dismissed_for: RefCell<Option<String>>,
}

impl ComposerState {
    pub fn new(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Message agent...  /  type / for commands")
                .auto_grow(1, 6)
                .submit_on_enter(true)
        });

        // Keep `input` observed by GPUI view invalidation and let the main app subscribe to InputEvent.
        // Also refresh windows on text edits when `render_composer` reads the value without explicit view tracking.
        cx.observe(&input, |_entity, app: &mut gpui_kit::App| {
            app.refresh_windows();
        })
        .detach();

        Self {
            input,
            menu_selected: 0,
            menu_open: Cell::new(false),
            menu_dismissed_for: RefCell::new(None),
        }
    }

    /// Programmatically replace the input text (useful for main-app shortcuts).
    pub fn set_input_text(&self, text: &str, window: &mut Window, cx: &mut Context<crate::state::PrimeAgentApp>) {
        let value = text.to_string();
        self.input.update(cx, |s, cx| {
            apply_text(s, value, window, cx);
        });
    }
}

fn apply_text(
    s: &mut TextareaState,
    text: String,
    window: &mut Window,
    cx: &mut Context<TextareaState>,
) {
    let character = text.encode_utf16().count() as u32;
    let has_newline = text.contains('\n');
    s.set_value(text, window, cx);
    if !has_newline {
        s.set_cursor_position(
            gpui_kit::base::input::Position { line: 0, character },
            window,
            cx,
        );
    }
    s.focus(window, cx);
}

fn slash_catalog_items() -> Vec<SlashCommandItem> {
    let from_asset = crate::components::slash_catalog::commands();
    if !from_asset.is_empty() {
        return from_asset;
    }
    [
        ("py", "Run Python directly in the persistent kernel", "<code>"),
        ("spawn", "Spawn a new child agent", "[task]"),
        ("compact", "Compact conversation context", ""),
        ("fork", "Branch the current session", ""),
        ("model", "Select model", "[search]"),
        ("effort", "Select reasoning/thinking level", "[low|high|max]"),
        ("thinking", "Select thinking level", "[level]"),
        ("goal", "Set or inspect thread goal", "[objective]"),
        ("refine", "Refine skills, memory, or harness", "[target]"),
        ("tree", "Show session branch tree", ""),
        ("export", "Export current session transcript", ""),
        ("clear", "Clear conversation view", ""),
    ]
    .into_iter()
    .map(|(name, description, hint)| SlashCommandItem {
        name: name.to_string(),
        description: description.to_string(),
        hint: hint.to_string(),
    })
    .collect()
}

fn icon_for_command(name: &str) -> &'static str {
    match name {
        "py" => "code",
        "spawn" | "plus" => "plus",
        "compact" | "refine" | "model" | "effort" | "thinking" => "sparkles",
        "fork" | "tree" => "arrow-up-right",
        "export" | "goal" => "arrow-up-right",
        "clear" => "x",
        _ => "command",
    }
}

/// If the input is a Slash command query (starts with `/` and has no whitespace after it),
/// return the lowercased prefix and matching commands (exact match ranked first).
fn slash_matches(text: &str) -> Option<(String, Vec<SlashEntry>)> {
    if !text.starts_with('/') {
        return None;
    }
    let prefix = &text[1..];
    if prefix.chars().any(|c| c.is_whitespace()) || prefix.contains('\n') {
        return None;
    }
    let q = prefix.to_lowercase();
    let mut entries: Vec<SlashEntry> = slash_catalog_items()
        .into_iter()
        .filter(|item| item.name.to_lowercase().starts_with(&q))
        .map(|item| SlashEntry {
            name: item.name,
            description: item.description,
            hint: item.hint,
        })
        .collect();
    entries.sort_by_key(|e| if e.name.to_lowercase() == q { 0 } else { 1 });
    Some((q, entries))
}

fn menu_is_open(state: &ComposerState, text: &str, entries: &[SlashEntry]) -> bool {
    if entries.is_empty() {
        return false;
    }
    if state.menu_dismissed_for.borrow().as_deref() == Some(text) {
        return false;
    }
    true
}

/// Apply a chosen Slash command into the input entity and update py_mode.
fn choose_slash_command(
    this: &mut crate::state::PrimeAgentApp,
    window: &mut Window,
    cx: &mut Context<crate::state::PrimeAgentApp>,
    command_name: &str,
) {
    let next_value = format!("/{} ", command_name);
    let input = this.composer.input.clone();
    input.update(cx, |s, cx| {
        apply_text(s, next_value, window, cx);
    });
    if command_name == "py" {
        this.py_mode = true;
    } else if command_name == "model" {
        // Keep py_mode untouched; cycling handled by the model pill if clicked.
    }
    this.composer.menu_selected = 0;
    *this.composer.menu_dismissed_for.borrow_mut() = None;
    this.composer.menu_open.set(false);
    cx.notify();
}

fn command_label_row(
    p: &ThemePalette,
    query: &str,
    entry: &SlashEntry,
    selected: bool,
    idx: usize,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let row_bg = if selected {
        p.c(&p.bg_active)
    } else {
        transparent_black()
    };
    let hover_bg = p.c(&p.bg_hover);
    let chevron_color = p.c(&p.border_strong);
    let name = entry.name.clone();
    let prefix_len = if query.is_empty() || name.to_lowercase().starts_with(query) {
        query.len().min(name.len())
    } else {
        0
    };
    let prefix_part = name[..prefix_len].to_string();
    let rest_part = name[prefix_len..].to_string();
    let primary = p.c(&p.text_primary);
    let accent = p.c(&p.accent);
    let muted = p.c(&p.text_muted);
    let faint = p.c(&p.text_faint);
    let icon_name = icon_for_command(&entry.name);
    let icon_color = if selected { accent } else { muted };
    let name_weight = if name == "py" || selected {
        FontWeight::BOLD
    } else {
        FontWeight::MEDIUM
    };
    let desc = entry.description.clone();
    let hint = entry.hint.clone();

    div()
        .id(SharedString::from(format!("slash-item-{}-{}", idx, name)))
        .w_full()
        .h(px(28.))
        .px_2()
        .rounded(px(4.))
        .bg(row_bg)
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_2()
        .on_click(cx.listener(move |this, _, window, cx| {
            choose_slash_command(this, window, cx, &name);
        }))
        .child(icon(icon_name, 12.0, icon_color))
        .child(
            div()
                .flex()
                .items_center()
                .w(px(104.))
                .flex_shrink_0()
                .font_family(FONT_MONO)
                .text_size(px(12.))
                .font_weight(name_weight)
                .child(div().text_color(accent).child(prefix_part))
                .child(div().text_color(primary).child(rest_part)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(10.5))
                .text_color(muted)
                .truncate()
                .child(desc),
        )
        .when(!hint.is_empty(), |d| {
            d.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.))
                    .text_color(faint)
                    .child(hint),
            )
        })
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .when(selected, |d| d.child(icon("corner-down-left", 11.0, chevron_color))),
        )
}

pub fn render_composer(
    p: &ThemePalette,
    props: &ComposerProps,
    state: &ComposerState,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> AnyElement {
    let value = state.input.read(cx).value().to_string();
    let query_and_entries = slash_matches(&value);
    let entries_all = query_and_entries.as_ref().map(|(_, e)| e.as_slice()).unwrap_or(&[]);
    let is_menu_open = menu_is_open(state, &value, entries_all);
    let query_str = query_and_entries.as_ref().map(|(q, _)| q.as_str()).unwrap_or("");
    let selected_idx = if is_menu_open {
        state.menu_selected.min(entries_all.len() - 1)
    } else {
        0
    };

    let border_color = if props.py_mode {
        p.c(&p.border_focus)
    } else {
        p.c(&p.border_subtle)
    };
    let box_bg = if props.py_mode {
        p.c(&p.code_bg)
    } else {
        p.c(&p.bg_input)
    };

    // ---- 1. Top toolbar ----
    let model_color = p.c(&p.text_primary);
    let model_hover_bg = p.c(&p.bg_hover);
    let chip_dot_color = p.c(&p.accent);
    let chevron_color = p.c(&p.text_muted);

    let model_dropdown_open = MODEL_DROPDOWN_OPEN.with(|open| open.get());
    let model_btn = div()
        .id("composer-model-btn")
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .bg(if model_dropdown_open { p.c(&p.bg_active) } else { transparent_black() })
        .hover(move |s| s.bg(model_hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1p5()
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            let leaf_key = RENDERING_COMPOSER_LEAF.with(|l| l.borrow().as_ref().map(|(id, _)| id.clone()));
            let next = MODEL_DROPDOWN_OPEN.with(|open| {
                let next = !open.get();
                open.set(next);
                next
            });
            MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = if next { leaf_key } else { None });
            this.open_dropdown = if next { Some("composer-model".into()) } else { None };
            if next {
                this.request_models_catalog(cx);
            }
            cx.notify();
        }))
        .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(chip_dot_color))
        .child(
            div()
                .text_size(px(11.))
                .text_color(model_color)
                .max_w(px(190.))
                .truncate()
                .child(if props.model_name.is_empty() { "Select model".to_string() } else { props.model_name.clone() }),
        )
        .child(icon("chevron-down", 11.0, chevron_color));

    let mut thinking_pill = div()
        .h(px(22.))
        .px_0p5()
        .rounded(px(4.))
        .bg(p.c(&p.bg_card))
        .flex()
        .items_center()
        .gap(px(1.));

    for level in THINKING_LEVELS {
        let is_active = props.thinking_level == level;
        let bg = if is_active { p.c(&p.bg_active) } else { transparent_black() };
        let fg = if is_active { p.c(&p.text_primary) } else { p.c(&p.text_muted) };
        let hover_fg = p.c(&p.text_primary);
        let level_str = level.to_string();
        thinking_pill = thinking_pill.child(
            div()
                .id(SharedString::from(format!("thinking-{}", level)))
                .h(px(18.))
                .px_1p5()
                .rounded(px(3.))
                .bg(bg)
                .hover(move |s| s.text_color(hover_fg))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .font_weight(if is_active { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                .text_color(fg)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    focus_composer_session(this, cx);
                    this.set_thinking_level(level_str.clone(), cx);
                }))
                .child(level),
        );
    }

    // Context indicator: exact percentage + bar, or `--%` with hollow track when None.
    let ctx_label = match props.ctx_percent {
        Some(pct) => format!("{}%", pct.min(100)),
        None => "--%".to_string(),
    };
    let ctx_fill_color = match props.ctx_percent {
        Some(pct) if pct > 80 => p.c(&p.warning),
        _ => p.c(&p.accent),
    };
    let ctx_bar = match props.ctx_percent {
        Some(pct) => {
            let clamped = pct.min(100) as f32;
            let fill_w = (48.0 * clamped / 100.0).max(if pct > 0 { 2.0 } else { 0.0 });
            div()
                .w(px(48.))
                .h(px(3.))
                .rounded_full()
                .bg(p.c(&p.bg_active))
                .overflow_hidden()
                .flex()
                .items_center()
                .child(
                    div()
                        .w(px(fill_w))
                        .h(px(3.))
                        .bg(ctx_fill_color),
                )
        }
        None => div()
            .w(px(48.))
            .h(px(3.))
            .rounded_full()
            .border_1()
            .border_color(p.c(&p.border_strong))
            .bg(transparent_black()),
    };

    let attach_hover_bg = p.c(&p.bg_hover);
    let paperclip_btn = div()
        .id("composer-attach-btn")
        .w(px(24.))
        .h(px(24.))
        .rounded(px(4.))
        .hover(move |s| s.bg(attach_hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .tooltip(|_window, _cx| {
            gpui_kit::component::tooltip::Tooltip::new("Attach files or images").build(_window, _cx)
        })
        .on_click(cx.listener(|_this, _, _, cx| {
            let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some("Attach files or images".into()),
            });
            cx.spawn(async move |this, async_cx| {
                if let Ok(Ok(Some(paths))) = rx.await {
                    let _ = this.update(async_cx, |app, cx| {
                        for path in paths {
                            app.add_attachment_path(path, cx);
                        }
                        cx.notify();
                    });
                }
            })
            .detach();
        }))
        .child(icon("paperclip", 13.0, p.c(&p.text_secondary)));

    let toolbar = div()
        .w_full()
        .h(px(30.))
        .px_2p5()
        .flex()
        .items_center()
        .gap_1p5()
        .child(model_btn)
        .child(thinking_pill)
        .child(div().flex_1())
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1p5()
                .mr_0p5()
                .child(
                    div()
                        .font_family(FONT_MONO)
                        .text_size(px(10.5))
                        .text_color(p.c(&p.text_secondary))
                        .child(ctx_label),
                )
                .child(ctx_bar),
        )
        .child(paperclip_btn);

    // ---- 2. Attachment chips ----
    let mut card = div()
        .w_full()
        .rounded(px(6.))
        .bg(box_bg)
        .border_1()
        .border_color(border_color)
        .flex()
        .flex_col()
        .child(toolbar);

    if model_dropdown_open {
        let models: Vec<String> = MODEL_RENDER_CACHE.with(|c| c.borrow().clone());
        let mut menu = div()
            .id("composer-model-menu")
            .mx_2p5()
            .mb_1()
            .max_h(px(300.))
            .overflow_y_scrollbar()
            .rounded(px(6.))
            .bg(p.c(&p.bg_elevated))
            .border_1()
            .border_color(p.c(&p.border_strong))
            .shadow_md()
            .flex()
            .flex_col()
            .p_1()
            .gap(px(1.));

        if models.is_empty() {
            menu = menu.child(
                div()
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .text_size(px(11.))
                    .text_color(p.c(&p.text_muted))
                    .child("Loading models..."),
            );
        } else {
            for (m_idx, model_name) in models.into_iter().enumerate() {
                let is_sel = model_name == props.model_name;
                let row_bg = if is_sel { p.c(&p.accent_soft) } else { transparent_black() };
                let hover_bg = p.c(&p.bg_hover);
                let label_col = if is_sel { p.c(&p.text_primary) } else { p.c(&p.text_secondary) };
                let target_model = model_name.clone();
                menu = menu.child(
                    div()
                        .id(SharedString::from(format!("composer-model-opt-{}", m_idx)))
                        .w_full()
                        .h(px(26.))
                        .px_2()
                        .rounded(px(4.))
                        .bg(row_bg)
                        .hover(move |s| s.bg(hover_bg))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap_2()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            MODEL_DROPDOWN_OPEN.with(|open| open.set(false));
                            MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = None);
                            this.open_dropdown = None;
                            focus_composer_session(this, cx);
                            this.select_model(target_model.clone(), cx);
                        }))
                        .child(
                            div()
                                .w(px(14.))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(is_sel, |d| d.child(icon("check", 12.0, p.c(&p.accent)))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.))
                                .text_color(label_col)
                                .child(model_name),
                        ),
                );
            }
        }
        card = card.child(menu);
    }


    if !props.attachments.is_empty() {
        let mut row = div()
            .w_full()
            .px_2p5()
            .pb_1p5()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5();
        for (idx, att) in props.attachments.iter().enumerate() {
            let chip_hover = p.c(&p.bg_hover);
            let att_text = att.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!("attach-chip-{}", idx)))
                    .max_w(px(220.))
                    .h(px(22.))
                    .px_1p5()
                    .rounded(px(4.))
                    .bg(p.c(&p.bg_card))
                    .border_1()
                    .border_color(p.c(&p.border_subtle))
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        icon(
                            if matches!(att.to_lowercase().rsplit('.').next(), Some("png" | "jpg" | "jpeg" | "webp" | "gif")) {
                                "image"
                            } else {
                                "paperclip"
                            },
                            11.0,
                            p.c(&p.text_muted),
                        ),
                    )
                    .child(
                        div()
                            .max_w(px(160.))
                            .truncate()
                            .text_size(px(10.5))
                            .text_color(p.c(&p.text_secondary))
                            .child(att_text.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("attach-remove-{}", idx)))
                            .w(px(16.))
                            .h(px(16.))
                            .rounded(px(3.))
                            .hover(move |s| s.bg(chip_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_attachment(idx, cx);
                            }))
                            .child(icon("x", 10.0, p.c(&p.text_muted))),
                    ),
            );
        }
        card = card.child(row);
    }

    // ---- 3. Input row + send/stop button ----
    let textarea_el = Textarea::new(&state.input)
        .appearance(false)
        .bordered(false)
        .w_full()
        .min_h(px(36.))
        .text_size(px(13.));

    let send_btn = if props.is_running {
        let stop_hover_bg = p.c(&p.bg_hover);
        div()
            .id("composer-stop-btn")
            .w(px(28.))
            .h(px(28.))
            .flex_shrink_0()
            .rounded(px(6.))
            .bg(p.c(&p.bg_active))
            .hover(move |s| s.bg(stop_hover_bg))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.abort_current(cx);
            }))
            .child(icon("square", 12.0, p.c(&p.text_primary)))
    } else {
        let accent = p.c(&p.accent);
        div()
            .id("composer-send-btn")
            .w(px(28.))
            .h(px(28.))
            .flex_shrink_0()
            .rounded(px(6.))
            .bg(accent)
            .opacity(0.9)
            .hover(move |s| s.opacity(1.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, window, cx| {
                let text = this.composer.input.read(cx).value().to_string();
                if text.trim().is_empty() { return; }
                this.submit_composer_text(&text, window, cx);
                this.attachments.clear();
                this.attachment_paths.clear();
                *this.composer.menu_dismissed_for.borrow_mut() = None;
                this.composer.menu_selected = 0;
                this.composer.input.update(cx, |st, cx| {
                    st.set_value("", window, cx);
                    st.focus(window, cx);
                });
                cx.notify();
            }))
            .child(icon("send", 13.0, p.c(&p.bg_base)))
    };

    let input_row = div()
        .w_full()
        .min_h(px(40.))
        .px_2p5()
        .pb_2()
        .pt_0p5()
        .flex()
        .items_end()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(textarea_el),
        )
        .child(send_btn);

    card = card.child(input_row);

    // ---- Slash completion menu (float above the composer card) ----
    let mut outer = div()
        .id("composer-root")
        .w_full()
        .relative()
        .flex()
        .flex_col()
        .capture_action(cx.listener(|this, _: &Enter, window, cx| {
            let text = this.composer.input.read(cx).value().to_string();
            if let Some((_, entries)) = slash_matches(&text) {
                if menu_is_open(&this.composer, &text, &entries) {
                    let idx = this.composer.menu_selected.min(entries.len() - 1);
                    let name = entries[idx].name.clone();
                    choose_slash_command(this, window, cx, &name);
                    cx.stop_propagation();
                    return;
                }
            }
        }))
        .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
            let text = this.composer.input.read(cx).value().to_string();
            if let Some((_, entries)) = slash_matches(&text) {
                if menu_is_open(&this.composer, &text, &entries) && !entries.is_empty() {
                    let len = entries.len();
                    let cur = this.composer.menu_selected.min(len - 1);
                    this.composer.menu_selected = (cur + len - 1) % len;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }))
        .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
            let text = this.composer.input.read(cx).value().to_string();
            if let Some((_, entries)) = slash_matches(&text) {
                if menu_is_open(&this.composer, &text, &entries) && !entries.is_empty() {
                    let len = entries.len();
                    let cur = this.composer.menu_selected.min(len - 1);
                    this.composer.menu_selected = (cur + 1) % len;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }))
        .capture_action(cx.listener(|this, _: &Escape, _, cx| {
            let text = this.composer.input.read(cx).value().to_string();
            let mut handled = false;
            if let Some((_, entries)) = slash_matches(&text) {
                if menu_is_open(&this.composer, &text, &entries) {
                    *this.composer.menu_dismissed_for.borrow_mut() = Some(text);
                    this.composer.menu_open.set(false);
                    cx.notify();
                    cx.stop_propagation();
                    handled = true;
                }
            }
            if !handled && MODEL_DROPDOWN_OPEN.with(|open| open.get()) {
                MODEL_DROPDOWN_OPEN.with(|open| open.set(false));
                MODEL_DROPDOWN_LEAF.with(|l| *l.borrow_mut() = None);
                this.open_dropdown = None;
                cx.notify();
                cx.stop_propagation();
                handled = true;
            }
            if !handled && this.py_mode {
                this.py_mode = false;
                cx.notify();
            }
        }));

    if is_menu_open {
        // Keep selected item inside the visible window of items.
        let total = entries_all.len();
        let window_start = if selected_idx >= SLASH_PAGE_SIZE {
            selected_idx + 1 - SLASH_PAGE_SIZE
        } else {
            0
        };
        let window_end = (window_start + SLASH_PAGE_SIZE).min(total);

        let mut menu = div()
            .w_full()
            .mb_1p5()
            .p_1()
            .rounded(px(6.))
            .bg(p.c(&p.bg_elevated))
            .border_1()
            .border_color(p.c(&p.border_strong))
            .shadow_md()
            .flex()
            .flex_col()
            .gap(px(1.));

        for (local_i, entry) in entries_all[window_start..window_end].iter().enumerate() {
            let abs_idx = window_start + local_i;
            menu = menu.child(command_label_row(
                p,
                query_str,
                entry,
                abs_idx == selected_idx,
                abs_idx,
                cx,
            ));
        }

        outer = outer.child(menu);
    }

    state.menu_open.set(is_menu_open);
    outer.child(card).into_any_element()
}

