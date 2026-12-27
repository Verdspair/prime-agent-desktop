use gpui_kit::{
    div, prelude::*, px, AnyElement, Context, FontWeight, Hsla, SharedString,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

#[derive(Clone, Debug)]
pub struct SettingsState {
    pub open_tab: usize, // 0 Appearance, 1 Layout, 2 Model, 3 Agents, 4 Shortcuts
    pub font_size: f32,
    pub gutter_px: f32,
    pub max_depth: usize,
    pub ctx_warn_threshold: u32,
    pub record_py_to_session: bool,
}

impl SettingsState {
    pub fn new() -> Self {
        Self {
            open_tab: 0,
            font_size: 12.0,
            gutter_px: 8.0,
            max_depth: 3,
            ctx_warn_threshold: 80,
            record_py_to_session: true,
        }
    }
}

impl Default for SettingsState {
    fn default() -> Self {
        Self::new()
    }
}

const TAB_TITLES: [&str; 5] = ["Appearance", "Layout", "Model", "Agents", "Shortcuts"];
const TAB_ICONS: [&str; 5] = ["palette", "layers", "cpu", "branch", "command"];

const THINKING_LEVELS: [&str; 4] = ["low", "high", "xhigh", "max"];

struct PaletteColors {
    bg_base: Hsla,
    bg_sidebar: Hsla,
    bg_card: Hsla,
    bg_elevated: Hsla,
    bg_hover: Hsla,
    bg_active: Hsla,
    border_subtle: Hsla,
    border_strong: Hsla,
    text_primary: Hsla,
    text_secondary: Hsla,
    text_muted: Hsla,
    text_faint: Hsla,
    accent: Hsla,
    accent_soft: Hsla,
}

impl PaletteColors {
    fn from_palette(p: &ThemePalette) -> Self {
        Self {
            bg_base: p.c(&p.bg_base),
            bg_sidebar: p.c(&p.bg_sidebar),
            bg_card: p.c(&p.bg_card),
            bg_elevated: p.c(&p.bg_elevated),
            bg_hover: p.c(&p.bg_hover),
            bg_active: p.c(&p.bg_active),
            border_subtle: p.c(&p.border_subtle),
            border_strong: p.c(&p.border_strong),
            text_primary: p.c(&p.text_primary),
            text_secondary: p.c(&p.text_secondary),
            text_muted: p.c(&p.text_muted),
            text_faint: p.c(&p.text_faint),
            accent: p.c(&p.accent),
            accent_soft: p.c(&p.accent_soft),
        }
    }
}

fn keycap(label: &str, c: &PaletteColors) -> AnyElement {
    div()
        .px_2()
        .py_0p5()
        .rounded(px(4.))
        .border_1()
        .border_color(c.border_strong)
        .bg(c.bg_card)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_size(px(10.5))
        .font_family("Maple Mono NF CN")
        .text_color(c.text_secondary)
        .child(label.to_string())
        .into_any_element()
}

fn stepper_button(
    id: &str,
    label: &str,
    c: &PaletteColors,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover_bg = c.bg_hover;
    let active_bg = c.bg_active;
    let border = c.border_strong;
    let text = c.text_primary;
    div()
        .id(SharedString::from(id.to_string()))
        .cursor_pointer()
        .w(px(26.))
        .h(px(24.))
        .rounded(px(4.))
        .border_1()
        .border_color(border)
        .bg(c.bg_card)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_size(px(13.))
        .text_color(text)
        .hover(move |s| s.bg(hover_bg).border_color(border))
        .active(move |s| s.bg(active_bg))
        .child(label.to_string())
}

fn section_label(text: &str, c: &PaletteColors) -> gpui_kit::Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c.text_primary)
        .child(text.to_string())
}

const THEME_PREF_PATH: &str = "assets/theme_pref.json";

fn persist_theme_choice(theme_name: &str) {
    let payload = serde_json::json!({ "theme_name": theme_name }).to_string();
    let _ = std::fs::write(THEME_PREF_PATH, payload);
}

fn render_appearance(
    app: &PrimeAgentApp,
    c: &PaletteColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let mut theme_cards = div().w_full().flex().flex_row().gap_3();
    for (idx, t) in app.themes.iter().enumerate() {
        let selected = app.theme_idx == idx;
        let card_bg = c.bg_base;
        let card_border = if selected { c.accent } else { c.border_strong };
        let hover_border = c.accent;
        let border_subtle = c.border_subtle;
        let preview_bg = t.c(&t.bg_base);
        let preview_accent = t.c(&t.accent);
        let preview_agent = t.c(&t.agent_msg);
        let preview_card = t.c(&t.bg_card);
        let label_color = if selected { c.text_primary } else { c.text_secondary };

                let theme_name_for_save = t.name.clone();
let card = div()
            .id(SharedString::from(format!("theme-card-{idx}")))
            .cursor_pointer()
            .w(px(150.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_2p5()
            .rounded(px(6.))
            .bg(card_bg)
            .border_2()
            .border_color(card_border)
            .hover(move |s| s.border_color(hover_border))
            .on_click(cx.listener(move |this, _, _, cx| {
                if idx < this.themes.len() {
                    this.theme_idx = idx;
                    persist_theme_choice(&theme_name_for_save);
                    this.sync_component_theme_mode(cx);
                    cx.notify();
                }
            }))
            .child(
                div()
                    .w_full()
                    .h(px(62.))
                    .rounded(px(4.))
                    .bg(preview_bg)
                    .border_1()
                    .border_color(border_subtle)
                    .p_1p5()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .w(px(22.))
                                    .h(px(4.))
                                    .rounded(px(2.))
                                    .bg(preview_accent),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(3.))
                                    .rounded(px(1.5))
                                    .bg(preview_card),
                            ),
                    )
                    .child(
                        div()
                            .w(px(96.))
                            .h(px(16.))
                            .rounded(px(3.))
                            .bg(preview_agent)
                            .flex()
                            .items_center()
                            .pl_1p5()
                            .child(
                                div()
                                    .w(px(48.))
                                    .h(px(3.))
                                    .rounded(px(1.5))
                                    .bg(preview_accent),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .child(
                                div()
                                    .w(px(72.))
                                    .h(px(12.))
                                    .rounded(px(3.))
                                    .bg(preview_card),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.))
                    .text_color(label_color)
                    .child(t.name.clone())
                    .child(
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(if selected { c.accent } else { preview_accent }),
                    ),
            );
        theme_cards = theme_cards.child(card);
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_4()
        .child(section_label("Theme palette", c))
        .child(theme_cards)
        .child(
            div()
                .w_full()
                .text_size(px(10.5))
                .text_color(c.text_muted)
                .child("Theme selection applies immediately and is saved to assets/theme_pref.json."),
        )
}

// Mini blueprint wireframes for the three tiling presets.
fn preset_blueprint(kind: usize, c: &PaletteColors, active: bool) -> AnyElement {
    let line = if active { c.accent } else { c.border_strong };
    let pane_bg = if active { c.accent_soft } else { c.bg_card };
    let outer_bg = c.bg_base;

    match kind {
        0 => {
            // Focus: one wide primary column and a slim sidebar column.
            div()
                .w_full()
                .h(px(64.))
                .p_1()
                .rounded(px(4.))
                .bg(outer_bg)
                .border_1()
                .border_color(line)
                .flex()
                .flex_row()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .rounded(px(2.))
                        .bg(pane_bg)
                        .border_1()
                        .border_color(line),
                )
                .child(
                    div()
                        .w(px(36.))
                        .h_full()
                        .rounded(px(2.))
                        .bg(c.bg_card)
                        .border_1()
                        .border_color(line),
                )
                .into_any_element()
        }
        1 => {
            // Command: lead pane on the left, right column split into two stacked agents.
            div()
                .w_full()
                .h(px(64.))
                .p_1()
                .rounded(px(4.))
                .bg(outer_bg)
                .border_1()
                .border_color(line)
                .flex()
                .flex_row()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .rounded(px(2.))
                        .bg(pane_bg)
                        .border_1()
                        .border_color(line),
                )
                .child(
                    div()
                        .flex_1()
                        .h_full()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .w_full()
                                .flex_1()
                                .rounded(px(2.))
                                .bg(c.bg_card)
                                .border_1()
                                .border_color(line),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex_1()
                                .rounded(px(2.))
                                .bg(c.bg_card)
                                .border_1()
                                .border_color(line),
                        ),
                )
                .into_any_element()
        }
        _ => {
            // Debug: 2x2 grid (code, variables, trace, test).
            div()
                .w_full()
                .h(px(64.))
                .p_1()
                .rounded(px(4.))
                .bg(outer_bg)
                .border_1()
                .border_color(line)
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .w_full()
                        .flex_1()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .rounded(px(2.))
                                .bg(pane_bg)
                                .border_1()
                                .border_color(line),
                        )
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .rounded(px(2.))
                                .bg(c.bg_card)
                                .border_1()
                                .border_color(line),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex_1()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .rounded(px(2.))
                                .bg(c.bg_card)
                                .border_1()
                                .border_color(line),
                        )
                        .child(
                            div()
                                .flex_1()
                                .h_full()
                                .rounded(px(2.))
                                .bg(c.bg_card)
                                .border_1()
                                .border_color(line),
                        ),
                )
                .into_any_element()
        }
    }
}

fn render_layout(
    app: &PrimeAgentApp,
    c: &PaletteColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let names = ["Focus", "Command", "Debug"];
    let subtitles = ["Single main line", "Multi-agent command", "Code and variables"];
    let mut cards = div().w_full().flex().flex_row().gap_3();
    for i in 0..3usize {
        let active = app.preset_idx == i;
        let border_col = if active { c.accent } else { c.border_strong };
        let hover_bg = c.bg_hover;
        let card = div()
            .id(SharedString::from(format!("preset-card-{i}")))
            .cursor_pointer()
            .flex_1()
            .flex()
            .flex_col()
            .gap_2()
            .p_2p5()
            .rounded(px(6.))
            .bg(c.bg_base)
            .border_1()
            .border_color(border_col)
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.apply_preset(i, cx);
                this.settings_open = false;
                cx.notify();
            }))
            .child(preset_blueprint(i, c, active))
            .child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if active { c.text_primary } else { c.text_secondary })
                    .child(names[i]),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(c.text_muted)
                    .child(subtitles[i]),
            );
        cards = cards.child(card);
    }

    let mut grid = div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(6.))
        .border_1()
        .border_color(c.border_subtle)
        .bg(c.bg_card)
        .overflow_hidden();
    let rows = [
        ("Alt+1", "Focus preset"),
        ("Alt+2", "Command preset"),
        ("Alt+3", "Debug preset"),
        ("Alt+/", "Toggle sidebar"),
        ("Alt+D / Alt+Shift+D", "Split right / down"),
        ("Ctrl+W", "Close focused pane"),
        ("Ctrl+Alt+Z", "Restore closed panes"),
        ("Ctrl+,", "Open settings"),
        ("Ctrl+Shift+T", "Cycle theme"),
    ];
    for (idx, (key, desc)) in rows.iter().enumerate() {
        let bg = if idx % 2 == 0 { c.bg_card } else { c.bg_base };
        grid = grid.child(
            div()
                .w_full()
                .h(px(30.))
                .px_3()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .bg(bg)
                .child(div().text_size(px(11.)).text_color(c.text_secondary).child(*desc))
                .child(keycap(key, c)),
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_4()
        .child(section_label("Tiling layout presets", c))
        .child(cards)
        .child(section_label("Layout shortcuts", c))
        .child(grid)
}

fn render_model(
    app: &PrimeAgentApp,
    c: &PaletteColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let current_model = app.model_name.clone();
    let refresh_btn = div()
        .id("settings-model-refresh")
        .cursor_pointer()
        .px_3()
        .h(px(28.))
        .rounded(px(4.))
        .border_1()
        .border_color(c.border_strong)
        .bg(c.bg_card)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.))
        .text_color(c.text_primary)
        .hover({
            let bg = c.bg_hover;
            move |s| s.bg(bg)
        })
        .on_click(cx.listener(|this, _, _, cx| {
            this.request_models_catalog(cx);
        }))
        .child("Refresh models");

    let mut model_list = div().w_full().flex().flex_col().gap_1p5();
    if app.available_models.is_empty() {
        model_list = model_list.child(
            div()
                .w_full()
                .p_2()
                .text_size(px(11.))
                .text_color(c.text_muted)
                .child("Loading models from daemon..."),
        );
    } else {
        for (idx, m) in app.available_models.iter().enumerate() {
            let is_active = *m == current_model;
            let bg = if is_active { c.accent_soft } else { c.bg_card };
            let border = if is_active { c.accent } else { c.border_subtle };
            let txt = if is_active { c.text_primary } else { c.text_secondary };
            let hover_bg = c.bg_hover;
            let target = m.clone();
            model_list = model_list.child(
                div()
                    .id(SharedString::from(format!("settings-model-item-{}", idx)))
                    .cursor_pointer()
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .hover(move |s| s.bg(hover_bg))
                    .flex()
                    .items_center()
                    .justify_between()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_model(target.clone(), cx);
                    }))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(txt)
                            .child(m.clone()),
                    )
                    .when(is_active, |d| d.child(icon("check", 13., c.accent))),
            );
        }
    }

    let mut levels = div().flex().flex_row().gap_2();
    for (idx, lvl) in THINKING_LEVELS.iter().enumerate() {
        let active = app.thinking_level == *lvl;
        let bg = if active { c.accent_soft } else { c.bg_card };
        let border_col = if active { c.accent } else { c.border_strong };
        let txt_col = if active { c.text_primary } else { c.text_secondary };
        let hover_bg = c.bg_hover;
        let lvl_str = lvl.to_string();
        levels = levels.child(
            div()
                .id(SharedString::from(format!("thinking-level-{idx}")))
                .cursor_pointer()
                .w(px(72.))
                .h(px(28.))
                .rounded(px(4.))
                .border_1()
                .border_color(border_col)
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(txt_col)
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_thinking_level(lvl_str.clone(), cx);
                }))
                .child(*lvl),
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(px(6.))
                .border_1()
                .border_color(c.border_subtle)
                .bg(c.bg_card)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(section_label("Available models", c))
                        .child(refresh_btn),
                )
                .child(model_list),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_2p5()
                .p_3()
                .rounded(px(6.))
                .border_1()
                .border_color(c.border_subtle)
                .bg(c.bg_card)
                .child(section_label("Thinking level", c))
                .child(levels)
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(c.text_muted)
                        .child("Applied directly to the daemon for the focused session."),
                ),
        )
}


thread_local! {
    static MAX_DEPTH_RESULT: std::cell::RefCell<Option<Result<usize, String>>> = const { std::cell::RefCell::new(None) };
    static MAX_DEPTH_IN_FLIGHT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MAX_DEPTH_LAST_QUERY: std::cell::RefCell<Option<std::time::Instant>> = const { std::cell::RefCell::new(None) };
}

fn spawn_max_depth_rpc(bridge: std::sync::Arc<crate::bridge_state::BridgeController>, sid: Option<String>, set_to: Option<usize>) {
    if MAX_DEPTH_IN_FLIGHT.with(|f| f.get()) { return; }
    let Some(client) = bridge.get_client() else { return; };
    MAX_DEPTH_IN_FLIGHT.with(|f| f.set(true));
    std::thread::spawn(move || {
        let method_params = match set_to {
            Some(next) => {
                let mut params = serde_json::json!({ "type": "set_rlm_max_depth", "maxDepth": next });
                if let Some(s) = &sid { params["activeSessionId"] = serde_json::json!(s); }
                params
            }
            None => {
                let mut params = serde_json::json!({ "type": "get_rlm_max_depth_status" });
                if let Some(s) = &sid { params["activeSessionId"] = serde_json::json!(s); }
                params
            }
        };
        let outcome: Result<usize, String> = client.call_blocking("daemon.raw", method_params, std::time::Duration::from_secs(10))
            .and_then(|res| {
                let md = res.get("maxDepth")
                    .or_else(|| res.get("result").and_then(|r| r.get("maxDepth")))
                    .and_then(|v| v.as_u64());
                match md {
                    Some(d) => Ok((d as usize).clamp(1, 10)),
                    None => Err("daemon response did not include maxDepth".into()),
                }
            });
        MAX_DEPTH_RESULT.with(|r| *r.borrow_mut() = Some(outcome));
        MAX_DEPTH_IN_FLIGHT.with(|f| f.set(false));
    });
}

pub fn sync_verified_max_depth(app: &mut PrimeAgentApp) {
    let result = MAX_DEPTH_RESULT.with(|r| r.borrow_mut().take());
    if let Some(res) = result {
        if let Ok(d) = res {
            app.settings.max_depth = d;
        }
    }
    if app.bridge_connected && app.settings.open_tab == 3 {
        let due = MAX_DEPTH_LAST_QUERY.with(|t| {
            let mut g = t.borrow_mut();
            match g.as_ref() {
                Some(inst) if inst.elapsed().as_secs_f32() < 5.0 => false,
                _ => { *g = Some(std::time::Instant::now()); true }
            }
        });
        if due {
            if let Some(b) = app.bridge.as_ref().cloned() {
                let sid = app.session_id_for_agent(app.focus_agent_idx);
                spawn_max_depth_rpc(b, sid, None);
            }
        }
    }
}

fn render_agents(
    app: &mut PrimeAgentApp,
    c: &PaletteColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    sync_verified_max_depth(app);
    let connected = app.bridge_connected;
    let depth = app.settings.max_depth;
    let request_depth_change = |this: &mut PrimeAgentApp, next: usize| {
        if !this.bridge_connected { return; }
        if let Some(b) = this.bridge.as_ref().cloned() {
            let sid = this.session_id_for_agent(this.focus_agent_idx);
            spawn_max_depth_rpc(b, sid, Some(next));
        }
    };
    let depth_minus = stepper_button("settings-depth-minus", "-", c).on_click(cx.listener(
        move |this, _, _, cx| {
            if !this.bridge_connected || this.settings.max_depth <= 1 { return; }
            let next = this.settings.max_depth - 1;
            request_depth_change(this, next);
            cx.notify();
        },
    ));
    let depth_plus = stepper_button("settings-depth-plus", "+", c).on_click(cx.listener(
        move |this, _, _, cx| {
            if !this.bridge_connected || this.settings.max_depth >= 10 { return; }
            let next = this.settings.max_depth + 1;
            request_depth_change(this, next);
            cx.notify();
        },
    ));

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3p5()
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .p_3()
                .rounded(px(6.))
                .border_1()
                .border_color(c.border_subtle)
                .bg(c.bg_card)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(section_label("Max spawn depth (RLM)", c))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(c.text_muted)
                                .child(if connected { "Applied to the daemon for this session (1 to 10)." } else { "Connect to the daemon to change spawn depth (1 to 10)." }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(depth_minus)
                        .child(
                            div()
                                .w(px(32.))
                                .text_size(px(12.))
                                .text_color(c.text_primary)
                                .text_center()
                                .child(format!("{depth}")),
                        )
                        .child(depth_plus),
                ),
        )
        .child(render_sidebar_click_card(c, cx))
}

fn render_sidebar_click_card(c: &PaletteColors, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {
    use crate::components::interaction_prefs::{self, SidebarClickAction};
    let cur = interaction_prefs::sidebar_click_action();
    let opts = [
        SidebarClickAction::MainPane,
        SidebarClickAction::FocusOnly,
        SidebarClickAction::NewPane,
    ];
    let mut btns = div().w_full().flex().flex_row().gap_2().pt_1();
    for (k, action) in opts.into_iter().enumerate() {
        let active = cur == action;
        let bg = if active { c.bg_active } else { c.bg_base };
        let border = if active { c.accent } else { c.border_subtle };
        let txt = if active { c.text_primary } else { c.text_secondary };
        btns = btns.child(
            div()
                .id(SharedString::from(format!("sb-click-opt-{}", k)))
                .cursor_pointer()
                .flex_1()
                .p_2()
                .rounded(px(5.))
                .bg(bg)
                .border_1()
                .border_color(border)
                .flex()
                .flex_col()
                .gap_1()
                .on_click(cx.listener(move |_this, _, _, cx| {
                    interaction_prefs::set_sidebar_click_action(action);
                    cx.notify();
                }))
                .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(txt).child(action.label()))
                .child(div().text_size(px(10.)).text_color(c.text_muted).child(action.description()))
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(6.))
        .border_1()
        .border_color(c.border_subtle)
        .bg(c.bg_card)
        .child(section_label("Click session in sidebar", c))
        .child(div().text_size(px(10.5)).text_color(c.text_muted).child("Choose what a single click does. Hold Ctrl+click to open beside temporarily; Shift+click to swap main pane."))
        .child(btns)
}

fn render_shortcuts(c: &PaletteColors) -> gpui_kit::Div {
    let rows = [
        ("Alt+D", "Split right"),
        ("Alt+Shift+D", "Split down"),
        ("Ctrl+W", "Close pane (view only)"),
        ("Ctrl+Alt+Z", "Restore closed panes"),
        ("Enter", "Send message"),
        ("Shift+Enter", "New line"),
        ("Alt+/", "Toggle sidebar"),
        ("Alt+1 / 2 / 3", "Presets"),
        ("Ctrl+,", "Settings"),
        ("Ctrl+Shift+T", "Cycle theme"),
        ("Escape", "Close dialog or menu"),
    ];

    let mut list = div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(6.))
        .border_1()
        .border_color(c.border_subtle)
        .bg(c.bg_card)
        .overflow_hidden();

    for (idx, (key, desc)) in rows.iter().enumerate() {
        let bg = if idx % 2 == 0 { c.bg_card } else { c.bg_base };
        list = list.child(
            div()
                .w_full()
                .h(px(34.))
                .px_3()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .bg(bg)
                .border_b_1()
                .border_color(c.border_subtle)
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c.text_secondary)
                        .child(*desc),
                )
                .child(keycap(key, c)),
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_3()
        .child(section_label("Keyboard shortcuts", c))
        .child(list)
}

fn render_tab_content(
    app: &mut PrimeAgentApp,
    state: &SettingsState,
    c: &PaletteColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let open_tab = app.settings.open_tab;
    let body: gpui_kit::Div = match open_tab {
        0 => render_appearance(app, c, cx),
        1 => render_layout(app, c, cx),
        2 => render_model(app, c, cx),
        3 => render_agents(app, c, cx),
        _ => render_shortcuts(c),
    };
    let _ = state;

    div()
        .flex_1()
        .h_full()
        .p_5()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .w_full()
                .text_size(px(15.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c.text_primary)
                .child(TAB_TITLES[open_tab.min(TAB_TITLES.len() - 1)]),
        )
        .child(body)
}

pub fn render_settings_modal(
    app: &mut PrimeAgentApp,
    state: &SettingsState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let c = PaletteColors::from_palette(app.theme());
    let active_tab = state.open_tab;

    let close_btn = div()
        .id("settings-close-btn")
        .cursor_pointer()
        .w(px(28.))
        .h(px(28.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .hover({
            let bg = c.bg_hover;
            move |s| s.bg(bg)
        })
        .on_click(cx.listener(|this, _, _, cx| {
            this.settings_open = false;
            cx.notify();
        }))
        .child(icon("x", 14., c.text_secondary));

    let titlebar = div()
        .w_full()
        .h(px(44.))
        .px_4()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_shrink_0()
        .border_b_1()
        .border_color(c.border_subtle)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(icon("sliders", 14., c.text_secondary))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c.text_primary)
                        .child("Settings"),
                ),
        )
        .child(close_btn);

    let mut sidebar = div()
        .w(px(168.))
        .h_full()
        .p_2()
        .flex()
        .flex_col()
        .gap_1()
        .flex_shrink_0()
        .bg(c.bg_sidebar)
        .border_r_1()
        .border_color(c.border_subtle);

    for i in 0..5usize {
        let selected = active_tab == i;
        let bg = if selected { c.bg_active } else { c.bg_sidebar };
        let txt_col = if selected { c.text_primary } else { c.text_secondary };
        let icon_col = if selected { c.accent } else { c.text_muted };
        let hover_bg = c.bg_hover;
        sidebar = sidebar.child(
            div()
                .id(SharedString::from(format!("settings-tab-{i}")))
                .cursor_pointer()
                .w_full()
                .h(px(34.))
                .px_2p5()
                .rounded(px(4.))
                .bg(bg)
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.open_tab = i;
                    if i == 2 {
                        this.request_models_catalog(cx);
                    }
                    cx.notify();
                }))
                .child(icon(TAB_ICONS[i], 13., icon_col))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(txt_col)
                        .child(TAB_TITLES[i]),
                ),
        );
    }

    let body = div()
        .w_full()
        .flex_1()
        .flex()
        .flex_row()
        .overflow_hidden()
        .child(sidebar)
        .child(render_tab_content(app, state, &c, cx));

    let modal = div()
        .id("settings-modal-box")
        .w(px(680.))
        .h(px(500.))
        .rounded(px(8.))
        .bg(c.bg_elevated)
        .border_1()
        .border_color(c.border_strong)
        .flex()
        .flex_col()
        .overflow_hidden()
        .shadow_md()
        .on_click(cx.listener(|_, _, _, cx| {
            cx.stop_propagation();
        }))
        .child(titlebar)
        .child(body);

    div()
        .id("settings-backdrop")
        .absolute()
        .left(px(0.))
        .top(px(0.))
        .size_full()
        .bg(backdrop_for_theme(app.theme()))
        .flex()
        .items_center()
        .justify_center()
        .on_click(cx.listener(|this, _, _, cx| {
            this.settings_open = false;
            cx.notify();
        }))
        .child(modal)
        .into_any_element()
}

fn backdrop_for_theme(p: &ThemePalette) -> gpui_kit::Hsla {
    let bg = p.bg_base.trim_start_matches('#');
    let r = u32::from_str_radix(&bg[0..2], 16).unwrap_or(0) as f32;
    let luma = r;
    let mut c: gpui_kit::Hsla = if luma > 140.0 {
        p.c(&p.accent) // Soft accent-tinted frosted veil in light mode
    } else {
        gpui_kit::rgb(0x000000).into()
    };
    c.a = 0.55;
    c
}
