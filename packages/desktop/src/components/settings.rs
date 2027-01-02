use crate::components::scroll_scope::{scroll_id, ScopedScrollableElement};

use gpui_kit::{

    deferred, div, prelude::*, px, relative, AnyElement, Context, FontWeight, Hsla, MouseButton, SharedString,

};



use crate::icons::icon;

use crate::state::PrimeAgentApp;

use crate::theme::ThemePalette;



#[derive(Clone, Debug)]

pub struct SettingsState {

    pub open_tab: usize, // 0 General, 1 Appearance, 2 Model, 3 Agents, 4 Daemons, 5 Layout, 6 Shortcuts

    pub font_size: f32,

    pub gutter_px: f32,

    pub max_depth: usize,

    pub ctx_warn_threshold: u32,

    pub record_py_to_session: bool,

    pub allow_agent_gui_commands: bool,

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

            allow_agent_gui_commands: std::env::var("PA_ALLOW_AGENT_GUI_COMMANDS").as_deref() != Ok("0"),

        }

    }

}



impl Default for SettingsState {

    fn default() -> Self {

        Self::new()

    }

}



const TAB_I18N_KEYS: [&str; 8] = ["settings.tab.general", "settings.tab.appearance", "settings.tab.model", "settings.tab.agents", "settings.tab.daemons", "settings.tab.layout", "settings.tab.shortcuts", "settings.tab.about"];

const TAB_ICONS: [&str; 8] = ["sliders", "palette", "cpu", "branch", "layers", "folder", "command", "prime-butterfly"];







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

        .whitespace_nowrap()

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



fn fmt_shortcut_combo_for(s: &str, os: crate::platform::TargetOs) -> String {
    s.split(" / ")
        .map(|part| crate::platform::fmt_shortcut_for(part, os))
        .collect::<Vec<_>>()
        .join(" / ")
}

fn fmt_shortcut_combo(s: &str) -> String {
    fmt_shortcut_combo_for(s, crate::platform::current_os())
}

fn persist_theme_choice(theme_name: &str) {
    let path = crate::platform::ui_pref_write_path("theme_pref.json");
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = serde_json::json!({ "theme_name": theme_name }).to_string();
    let _ = std::fs::write(path, payload);
}



fn render_appearance(

    app: &PrimeAgentApp,

    c: &PaletteColors,

    cx: &mut Context<PrimeAgentApp>,

) -> gpui_kit::Div {

    let mut theme_cards = div().w_full().min_w_0().flex().flex_row().flex_wrap().gap_3();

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

            .w(px(164.))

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

            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {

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

                                    .w(px(16.))

                                    .h(px(4.))

                                    .rounded(px(2.))

                                    .bg(preview_agent),

                            ),

                    )

                    .child(

                        div()

                            .w_full()

                            .flex_1()

                            .rounded(px(3.))

                            .bg(preview_card),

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

                    .child(div().flex_1().min_w_0().truncate().child(t.name.clone()))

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



    let rc = crate::components::settings_real::RealColors::from_palette(app.theme());

    div()

        .w_full()

        .flex()

        .flex_col()

        .gap_4()

        .child(section_label(crate::i18n::tr("settings.appearance.theme_palette_trans"), c))

        .child(theme_cards)

        .child(

            div()

                .w_full()

                .min_w_0()

                .text_size(px(10.5))

                .text_color(c.text_muted)

                .child(crate::i18n::tr("settings.appearance.theme_saved_file_hint")),

        )

        .child(crate::components::settings_real::render_appearance_prefs_real_section(app, &rc, cx))

        .child(render_code_expand_default_card(c, cx))
        .child(render_path_pills_card(c, cx))

        .child(render_sidebar_click_card(c, cx))

        .child(render_sidebar_metric_card(c, cx))

}



fn render_code_expand_default_card(c: &PaletteColors, _cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Stateful<gpui_kit::Div> {

    let cur_on = crate::components::code_display_prefs::code_expanded_by_default();

    let off_bg = if !cur_on { c.accent } else { c.bg_hover };

    let off_fg = if !cur_on { c.bg_base } else { c.text_primary };

    let on_bg = if cur_on { c.accent } else { c.bg_hover };

    let on_fg = if cur_on { c.bg_base } else { c.text_primary };

    div()

        .id("appearance-code-default-card")

        .w_full()

        .min_w_0()

        .flex()

        .flex_col()

        .gap_2()

        .p_3()

        .rounded(px(6.))

        .bg(c.bg_card)

        .border_1()

        .border_color(c.border_subtle)

        .child(

            div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).text_color(c.text_primary)

                .child(crate::i18n::tr("settings.appearance.expand_code")),

        )

        .child(

            div().text_size(px(10.5)).text_color(c.text_muted)

                .child(crate::i18n::tr("settings.appearance.expand_code_desc")),

        )

        .child(

            div().w_full().flex().flex_row().gap_2()

                .child(

                    div()

                        .id("code-expand-default-off")

                        .debug_selector(|| "code-expand-default-off".to_string())

                        .cursor_pointer()

                        .px_2p5().py_1().rounded(px(4.)).bg(off_bg).text_size(px(11.)).text_color(off_fg)

                        .on_mouse_down(MouseButton::Left, |_ev, _w, cx: &mut gpui_kit::App| {

                            crate::components::code_display_prefs::set_code_expanded_by_default(false, cx);

                            cx.stop_propagation();

                        })

                        .child(crate::i18n::tr("settings.appearance.expand_code_off")),

                )

                .child(

                    div()

                        .id("code-expand-default-on")

                        .debug_selector(|| "code-expand-default-on".to_string())

                        .cursor_pointer()

                        .px_2p5().py_1().rounded(px(4.)).bg(on_bg).text_size(px(11.)).text_color(on_fg)

                        .on_mouse_down(MouseButton::Left, |_ev, _w, cx: &mut gpui_kit::App| {

                            crate::components::code_display_prefs::set_code_expanded_by_default(true, cx);

                            cx.stop_propagation();

                        })

                        .child(crate::i18n::tr("settings.appearance.expand_code_on")),

                ),

        )

}



fn render_layout(

    app: &mut PrimeAgentApp,

    c: &PaletteColors,

    cx: &mut Context<PrimeAgentApp>,

) -> gpui_kit::Div {

    let p = app.theme().clone();

    let mut grid = div()

        .w_full()

        .min_w_0()

        .flex()

        .flex_col()

        .rounded(px(6.))

        .border_1()

        .border_color(c.border_subtle)

        .bg(c.bg_card)

        .overflow_hidden();

    let rows = [

        ("Alt+D / Alt+Shift+D", crate::i18n::tr("settings.shortcut.split_right_down")),

        ("Ctrl+Shift+W", crate::i18n::tr("settings.shortcut.close_pane")),

        ("Ctrl+Alt+Z", crate::i18n::tr("settings.shortcut.undo_close_pane")),

        ("Alt+/", crate::i18n::tr("settings.shortcut.toggle_sidebar")),

        ("Ctrl+Shift+P", crate::i18n::tr("settings.shortcut.palette")),

        ("Ctrl+Shift+F", crate::i18n::tr("settings.shortcut.focus_sidebar_search")),

        ("Ctrl+F", crate::i18n::tr("settings.shortcut.search_conversation")),

    ];

    for (idx, (key, desc)) in rows.iter().enumerate() {

        let bg = if idx % 2 == 0 { c.bg_card } else { c.bg_base };

        grid = grid.child(

            div()

                .w_full()

                .h(px(32.))

                .px_3()

                .flex()

                .flex_row()

                .items_center()

                .justify_between()

                .bg(bg)

                .border_b_1()

                .border_color(c.border_subtle)

                .child(div().text_size(px(11.)).text_color(c.text_secondary).child(*desc))

                .child(keycap(&fmt_shortcut_combo(key), c)),

        );

    }



    div()

        .w_full()

        .flex()

        .flex_col()

        .gap_4()

        .child(crate::components::layout_profiles::render_profiles_section(app, &p, cx))

        .child(section_label(crate::i18n::tr("settings.layout.shortcuts"), c))

        .child(grid)

}



fn render_model(

    app: &mut PrimeAgentApp,

    c: &PaletteColors,

    cx: &mut Context<PrimeAgentApp>,

) -> gpui_kit::Div {

    let current_model = app.model_name.clone();

    let refresh_btn = div()

        .id("settings-model-refresh")

        .flex_shrink_0()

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

        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {

            this.request_models_catalog(cx);

        }))

        .child(crate::i18n::tr("settings.model.refresh_session_models"));



    let mut model_list = div().w_full().min_w_0().flex().flex_col().gap_1p5();

    if app.available_models.is_empty() {

        model_list = model_list.child(

            div()

                .w_full()

                .p_2()

                .text_size(px(11.))

                .text_color(c.text_muted)

                .child(crate::i18n::tr("settings.model.loading")),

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

                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {

                        this.select_model(target.clone(), cx);

                        cx.notify();

                    }))

                    .child(

                        div()

                            .text_size(px(11.5))

                            .text_color(txt)

                            .child(m.clone()),

                    ),

            );

        }

    }



    let focus_idx = app.focus_agent_idx;
    let cur_thinking = app.resolved_thinking_level_for_agent(focus_idx);
    let avail_levels = app.resolved_thinking_levels_for_agent(focus_idx);
    let mut levels = div().w_full().flex().flex_row().flex_wrap().items_center().gap_2();

    match crate::thinking_levels::pill_display_mode(&avail_levels) {
        crate::thinking_levels::ThinkingPillMode::Hidden => {
            levels = levels.child(
                div()
                    .id("settings-thinking-unsupported")
                    .debug_selector(|| "settings-thinking-unsupported".to_string())
                    .text_size(px(11.))
                    .text_color(c.text_muted)
                    .child(crate::thinking_levels::unsupported_notice()),
            );
        }
        crate::thinking_levels::ThinkingPillMode::Fixed(lvl) => {
            let dbg_id = format!("settings-thinking-{}", lvl);
            levels = levels
                .child(
                    div()
                        .id(SharedString::from(dbg_id.clone()))
                        .debug_selector(move || dbg_id.clone())
                        .px_3()
                        .h(px(26.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(c.accent)
                        .bg(c.accent_soft)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(c.accent)
                        .child(lvl.to_string()),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(c.text_muted)
                        .child(crate::thinking_levels::fixed_level_notice(lvl)),
                );
        }
        crate::thinking_levels::ThinkingPillMode::Selectable { levels: opts, .. } => {
            for lvl in opts {
                let active = cur_thinking.eq_ignore_ascii_case(lvl);
                let bg = if active { c.accent_soft } else { c.bg_base };
                let border = if active { c.accent } else { c.border_subtle };
                let txt = if active { c.accent } else { c.text_secondary };
                let dbg_id = format!("settings-thinking-{}", lvl);
                let lvl_owned = lvl.clone();
                levels = levels.child(
                    div()
                        .id(SharedString::from(dbg_id.clone()))
                        .debug_selector(move || dbg_id.clone())
                        .cursor_pointer()
                        .px_3()
                        .h(px(26.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(border)
                        .bg(bg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .text_color(txt)
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                            this.set_thinking_level_for_agent(this.focus_agent_idx, lvl_owned.clone(), cx);
                            cx.notify();
                        }))
                        .child(lvl.clone()),
                );
            }
        }
    }



    let rc = crate::components::settings_real::RealColors::from_palette(app.theme());

    div()

        .w_full()

        .flex()

        .flex_col()

        .gap_4()

        .child(crate::components::settings_real::render_model_real_section(app, &rc, cx))

        .child(section_label(crate::i18n::tr("settings.model.session_overrides"), c))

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

                .child(section_label(crate::i18n::tr("settings.model.available_session_models"), c))

                .child(refresh_btn)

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

                .child(section_label(crate::i18n::tr("settings.model.session_thinking_level"), c))

                .child(levels)

                .child(

                    div()

                        .text_size(px(10.5))

                        .text_color(c.text_muted)

                        .child(crate::i18n::tr("settings.model.thinking_desc")),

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

                        .child(section_label(crate::i18n::tr("settings.model.max_depth"), c))

                        .child(

                            div()

                                .text_size(px(10.5))

                                .text_color(c.text_muted)

                                .child(if connected { crate::i18n::tr("settings.agents.max_depth_desc_connected") } else { crate::i18n::tr("settings.agents.max_depth_desc_disconnected") }),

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

        .child(render_sidebar_metric_card(c, cx))

        .child(render_agent_gui_policy_card(app, c, cx))

}



fn render_agent_gui_policy_card(app: &PrimeAgentApp, c: &PaletteColors, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {

    let enabled = app.settings.allow_agent_gui_commands;

    let btn_label = if enabled { crate::i18n::tr("common.enabled") } else { crate::i18n::tr("common.disabled") };

    div()

        .w_full()

        .flex()

        .flex_row()

        .items_center()

        .justify_between()

        .p_3()

        .gap_3()

        .rounded(px(6.))

        .border_1()

        .border_color(c.border_subtle)

        .bg(c.bg_card)

        .child(

            div()

                .flex_1()

                .min_w_0()

                .flex()

                .flex_col()

                .gap_1()

                .child(div().min_w_0().truncate().child(section_label(crate::i18n::tr("settings.agents.gui_commands"), c)))

                .child(

                    div()

                        .min_w_0()

                        .truncate()

                        .text_size(px(10.5))

                        .text_color(c.text_muted)

                        .child(crate::i18n::tr("settings.agents.gui_commands_desc")),

                ),

        )

        .child(

            div()

                .id("settings-allow-agent-gui-commands")

                .flex_shrink_0()

                .cursor_pointer()

                .px_3()

                .py_1p5()

                .rounded(px(4.))

                .bg(if enabled { c.accent } else { c.bg_elevated })

                .text_color(if enabled { c.bg_base } else { c.text_secondary })

                .child(btn_label)

                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {

                    this.settings.allow_agent_gui_commands = !this.settings.allow_agent_gui_commands;

                    let on = this.settings.allow_agent_gui_commands;

                    if let Some(b) = this.bridge.as_ref() {

                        b.send_rpc("gui.setPolicy", serde_json::json!({ "allow_agent_gui_commands": on }));

                    }

                    cx.notify();

                })),

        )

}





fn render_sidebar_metric_card(c: &PaletteColors, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {

    use crate::components::sidebar_prefs::{self, SidebarMetric};

    let cur = sidebar_prefs::metric();

    let mut row = div().w_full().flex().flex_row().gap_2().pt_1();

    for (k, m) in SidebarMetric::all().into_iter().enumerate() {

        let active = cur == m;

        let bg = if active { c.bg_active } else { c.bg_base };

        let border = if active { c.accent } else { c.border_subtle };

        let txt = if active { c.text_primary } else { c.text_secondary };

        row = row.child(

            div()

                .id(SharedString::from(format!("sb-metric-opt-{}", k)))

                .cursor_pointer()

                .flex_1()

                .min_w_0()

                .p_2()

                .rounded(px(5.))

                .bg(bg)

                .border_1()

                .border_color(border)

                .flex()

                .flex_col()

                .items_center()

                .gap_1()

                .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _, _, cx| {

                    sidebar_prefs::set_metric(m);

                    cx.notify();

                }))

                .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(txt).child(m.label()))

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

        .child(section_label(crate::i18n::tr("settings.sidebar.metric_label"), c))

        .child(div().text_size(px(10.5)).text_color(c.text_muted).child(crate::i18n::tr("settings.sidebar.metric_desc")))

        .child(row)

}



fn render_path_pills_card(c: &PaletteColors, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Stateful<gpui_kit::Div> {
    let _ = cx;
    let cur_on = crate::components::path_pills::path_pills_enabled();
    let off_bg = if !cur_on { c.accent } else { c.bg_hover };
    let off_fg = if !cur_on { c.bg_base } else { c.text_primary };
    let on_bg = if cur_on { c.accent } else { c.bg_hover };
    let on_fg = if cur_on { c.bg_base } else { c.text_primary };

    div()
        .id("appearance-path-pills-card")
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(6.))
        .bg(c.bg_card)
        .border_1()
        .border_color(c.border_subtle)
        .child(
            div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).text_color(c.text_primary)
                .child("Render file paths as clickable pills"),
        )
        .child(
            div().text_size(px(10.5)).text_color(c.text_muted)
                .child(format!("Turn file and folder paths in messages into clickable capsules that open in {} (enabled by default).", crate::platform::file_manager_name())),
        )
        .child(
            div().w_full().flex().flex_row().gap_2()
                .child(
                    div()
                        .id("path-pills-enabled-on")
                        .cursor_pointer()
                        .px_2p5().py_1().rounded(px(4.)).bg(on_bg).text_size(px(11.)).text_color(on_fg)
                        .on_mouse_down(MouseButton::Left, |_ev, _w, cx: &mut gpui_kit::App| {
                            crate::components::path_pills::set_path_pills_enabled(true, cx);
                            cx.stop_propagation();
                        })
                        .child("Enabled"),
                )
                .child(
                    div()
                        .id("path-pills-enabled-off")
                        .cursor_pointer()
                        .px_2p5().py_1().rounded(px(4.)).bg(off_bg).text_size(px(11.)).text_color(off_fg)
                        .on_mouse_down(MouseButton::Left, |_ev, _w, cx: &mut gpui_kit::App| {
                            crate::components::path_pills::set_path_pills_enabled(false, cx);
                            cx.stop_propagation();
                        })
                        .child("Disabled"),
                ),
        )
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

        let (action_label, action_desc) = match action {

            SidebarClickAction::MainPane => (crate::i18n::tr("settings.click.replace_main"), crate::i18n::tr("settings.click.replace_main_desc")),

            SidebarClickAction::FocusOnly => (crate::i18n::tr("settings.click.focus_only"), crate::i18n::tr("settings.click.focus_only_desc")),

            SidebarClickAction::NewPane => (crate::i18n::tr("settings.click.open_split"), crate::i18n::tr("settings.click.open_split_desc")),

        };

        let bg = if active { c.bg_active } else { c.bg_base };

        let border = if active { c.accent } else { c.border_subtle };

        let txt = if active { c.text_primary } else { c.text_secondary };

        btns = btns.child(

            div()

                .id(SharedString::from(format!("sb-click-opt-{}", k)))

                .cursor_pointer()

                .flex_1()

                .min_w_0()

                .p_2()

                .rounded(px(5.))

                .bg(bg)

                .border_1()

                .border_color(border)

                .flex()

                .flex_col()

                .gap_1()

                .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _, _, cx| {

                    let pref = crate::components::settings_real::action_to_default_click(action);

                    crate::components::settings_real::set_default_click_behavior_pref(pref);

                    cx.notify();

                }))

                .child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).text_color(txt).child(action_label))

                .child(div().text_size(px(10.)).text_color(c.text_muted).line_clamp(2).child(action_desc))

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

        .child(section_label(crate::i18n::tr("settings.sidebar.click_label"), c))

        .child(div().text_size(px(10.5)).text_color(c.text_muted).line_clamp(2).child(crate::i18n::tr("settings.sidebar.click_desc_full")))

        .child(btns)

}



fn render_shortcuts(c: &PaletteColors) -> gpui_kit::Div {

    let mut rows: Vec<(&'static str, &'static str)> = vec![
        ("Enter / Ctrl+Enter", crate::i18n::tr("settings.shortcut.send")),
        ("Shift+Enter", crate::i18n::tr("settings.shortcut.newline")),
        ("Ctrl+N", crate::i18n::tr("settings.shortcut.new_session")),
        ("Ctrl+,", crate::i18n::tr("settings.shortcut.toggle_settings")),
        ("Ctrl+Shift+P / Ctrl+K", crate::i18n::tr("settings.shortcut.open_command_palette")),
        ("Ctrl+F", crate::i18n::tr("settings.shortcut.search_conversation")),
        ("Ctrl+Shift+F", crate::i18n::tr("settings.shortcut.search_sidebar_sessions")),
        ("Ctrl+R", crate::i18n::tr("slash.cmd.heartbeats.description")),
        ("Ctrl+L", crate::i18n::tr("palette.action.switch_model")),
        ("Ctrl+O", crate::i18n::tr("settings.shortcut.cycle_chat_verbosity")),
        ("Alt+S", crate::i18n::tr("composer.steer_tip")),
        ("Esc Esc", crate::i18n::tr("slash.cmd.tree.description")),
        ("Ctrl+Shift+W", crate::i18n::tr("settings.shortcut.close_pane")),
        ("Ctrl+Alt+Z", crate::i18n::tr("settings.shortcut.undo_close_only")),
        ("Alt+D / Alt+Shift+D", crate::i18n::tr("settings.shortcut.split_pane_right_down")),
        ("Alt+/", crate::i18n::tr("settings.shortcut.toggle_sidebar")),
        ("Alt+1 / 2 / 3", crate::i18n::tr("settings.shortcut.switch_layout_preset")),
        ("Ctrl+Shift+T", crate::i18n::tr("settings.shortcut.cycle_theme")),
        ("Esc", crate::i18n::tr("settings.shortcut.close_dialog_or_interrupt")),
    ];
    if crate::platform::current_os() == crate::platform::TargetOs::MacOs {
        let is_zh = crate::i18n::locale().starts_with("zh");
        rows.push(("Cmd+W", if is_zh { "关闭窗口" } else { "Close window" }));
        rows.push(("Cmd+Q", if is_zh { "退出 Prime Agent" } else { "Quit Prime Agent" }));
    }



    let mut list = div()

        .w_full()

        .min_w_0()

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

                .gap_3()

                .flex()

                .flex_row()

                .items_center()

                .justify_between()

                .bg(bg)

                .border_b_1()

                .border_color(c.border_subtle)

                .child(

                    div()

                        .flex_1()

                        .min_w_0()

                        .truncate()

                        .text_size(px(11.5))

                        .text_color(c.text_secondary)

                        .child(*desc),

                )

                .child(div().flex_shrink_0().child(keycap(&fmt_shortcut_combo(key), c))),

        );

    }



    div()

        .w_full()

        .flex()

        .flex_col()

        .gap_3()

        .child(section_label(crate::i18n::tr("settings.shortcuts.live_title"), c))

        .child(list)

}



fn render_tab_content(

    app: &mut PrimeAgentApp,

    state: &SettingsState,

    c: &PaletteColors,

    cx: &mut Context<PrimeAgentApp>,

) -> AnyElement {

    crate::components::settings_real::ensure_settings_loaded(app, cx);

    let open_tab = app.settings.open_tab.min(TAB_I18N_KEYS.len() - 1);

    let rc = crate::components::settings_real::RealColors::from_palette(app.theme());

    let body = match open_tab {

        0 => {

            let p = app.theme();

            let lang_card = div()

                .w_full().min_w_0().p_4().mb_3().rounded(px(8.))

                .bg(p.c(&p.bg_card)).border_1().border_color(p.c(&p.border_subtle))

                .child(crate::i18n_gpui::render_language_selector(

                    cx,

                    crate::i18n_gpui::LanguageSelectorColors {

                        accent: p.c(&p.accent), accent_soft: p.c(&p.accent_soft), bg_base: p.c(&p.bg_base),

                        border_subtle: p.c(&p.border_subtle), text_primary: p.c(&p.text_primary),

                        text_secondary: p.c(&p.text_secondary), text_muted: p.c(&p.text_muted),

                    },

                ));

            div().flex().flex_col().w_full().child(lang_card)

                .child(crate::components::settings_real::render_general_real_section(app, &rc, cx)).into_any_element()

        }

        1 => render_appearance(app, c, cx).into_any_element(),

        2 => render_model(app, c, cx).into_any_element(),

        3 => render_agents(app, c, cx).into_any_element(),

        4 => crate::components::daemon_manager_panel::render_daemon_manager_panel(

            app,

            &rc,

            crate::components::settings_real::settings_store_snapshot(|s| s.daemons_state),

            crate::components::settings_real::settings_store_snapshot(|s| s.is_switching()),

            cx,

        )

        .into_any_element(),

        5 => render_layout(app, c, cx).into_any_element(),

        6 => render_shortcuts(c).into_any_element(),

        _ => {

            let p = app.theme();

            crate::components::app_updater::render_about_section(p, cx)

        },

    };

    let _ = state;



    div()

        .flex_1()

        .min_w_0()

        .min_h_0()

        .h_full()

        .p_5()

        .flex()

        .flex_col()

        .gap_3p5()

        .overflow_hidden()

        .child(

            div()

                .w_full()

                .min_w_0()

                .flex_shrink_0()

                .truncate()

                .text_size(px(15.))

                .font_weight(FontWeight::MEDIUM)

                .text_color(c.text_primary)

                .child(crate::i18n::tr(TAB_I18N_KEYS[open_tab])),

        )

        .child(

            div()

                .debug_selector(|| format!("settings-tab-scroll-{}", open_tab))

                .w_full()

                .min_w_0()

                .flex_1()

                .min_h_0()

                .overflow_y_scrollbar_id(scroll_id("settings-tab-scroll", open_tab))

                .child(

                    div()

                        .w_full()

                        .min_w_0()

                        .flex()

                        .flex_col()

                        .child(body),

                ),

        )

        .into_any_element()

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

        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
            let _ = crate::components::daemon_manager_panel::cancel_daemon_alias_edit();
            this.settings_open = false;
            cx.notify();
            cx.stop_propagation();
        }))

        .on_scroll(|_, _, cx| cx.stop_propagation())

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

                        .child(crate::i18n::tr("settings.title")),

                ),

        )

        .child(close_btn);



    let mut sidebar = div()
        .id("settings-sidebar-rail")
        .w(px(168.))
        .h_full()
        .p_2()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_1()
        .flex_shrink_0()
        .bg(c.bg_sidebar)
        .border_r_1()
        .border_color(c.border_subtle);



    for i in 0..TAB_I18N_KEYS.len() {

        let selected = active_tab == i;

        let bg = if selected { c.bg_active } else { c.bg_sidebar };

        let txt_col = if selected { c.text_primary } else { c.text_secondary };

        let icon_col = if selected { c.accent } else { c.text_muted };

        let hover_bg = c.bg_hover;

        sidebar = sidebar.child(

            div()

                .id(SharedString::from(format!("settings-tab-{i}")))

                .debug_selector(|| format!("settings-tab-btn-{i}"))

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

                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {

                    this.settings.open_tab = i;

                    if i == 2 {

                        this.request_models_catalog(cx);

                    }

                    crate::components::settings_real::ensure_settings_loaded(this, cx);

                    cx.notify();

                }))

                .child(icon(TAB_ICONS[i], 13., icon_col))

                .child(

                    div()

                        .text_size(px(12.))

                        .text_color(txt_col)

                        .child(crate::i18n::tr(TAB_I18N_KEYS[i])),

                ),

        );

    }



    let body = div()

        .w_full()

        .flex_1()

        .min_w_0()

        .min_h_0()

        .flex()

        .flex_row()

        .overflow_hidden()

        .child(sidebar)

        .child(render_tab_content(app, state, &c, cx));



    let modal = div()

        .id("settings-modal-box")

        .debug_selector(|| "settings-modal-box".to_string())

        .occlude()

        .w(px(920.))

        .max_w(relative(0.94))

        .h(px(660.))

        .max_h(relative(0.9))

        .rounded(px(8.))

        .bg(c.bg_elevated)

        .border_1()

        .border_color(c.border_strong)

        .flex()

        .flex_col()

        .overflow_hidden()

        .shadow_md()

        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .child(titlebar)
        .child(body);

    deferred(
        div()
            .id("settings-backdrop")
            .debug_selector(|| "settings-backdrop".to_string())
            .occlude()
            .absolute()
            .inset_0()
            .bg(backdrop_for_theme(app.theme()))
            .flex()
            .items_center()
            .justify_center()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                let _ = crate::components::daemon_manager_panel::cancel_daemon_alias_edit();
                this.settings_open = false;
                cx.notify();
            }))
            .child(
                gpui_kit::canvas(
                    |_bounds, _w, _cx| (),
                    |_bounds, _state, window, _cx| {
                        window.set_window_cursor_style(gpui_kit::CursorStyle::Arrow);
                    },
                )
                .absolute()
                .inset_0(),
            )
            .child(modal),
    )
    .with_priority(100)
    .into_any_element()

}



#[cfg(all(test, feature = "test-support"))]

mod settings_modal_e2e_tests {

    use super::*;

    use gpui_kit::{

        point, px, App, Context, InteractiveElement, IntoElement, ParentElement, Render, Styled,

        TestAppContext, Window,

    };



    struct ModalCursorHarness {

        app: gpui_kit::Entity<PrimeAgentApp>,

        underlying_clicks: std::rc::Rc<std::cell::Cell<usize>>,

    }



    impl Render for ModalCursorHarness {

        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {

            let clicks_bg = self.underlying_clicks.clone();

            let clicks_fg = self.underlying_clicks.clone();

            let app_entity = self.app.clone();

            let modal = app_entity.update(cx, |app, app_cx| {

                if app.settings_open {

                    let s_snap = app.settings.clone();

                    render_settings_modal(app, &s_snap, app_cx)

                } else {

                    div().into_any_element()

                }

            });

            div()

                .size_full()

                .relative()

                .child(

                    div()

                        .size_full()

                        .child(

                            crate::components::chat_interaction::SelectableText::new(

                                "underlying selectable chat text that wants an IBeam cursor",

                                "test-card-key",

                                "test-block-key",

                                0,

                                None,

                                gpui_kit::Hsla { h: 0., s: 0., l: 0.5, a: 1. },

                                Vec::new(),

                            )

                            .into_any_element(),

                        )

                        .child(

                            div()

                                .id("under-btn-bg")

                                .debug_selector(|| "under-btn-bg".to_string())

                                .w(px(100.))

                                .h(px(40.))

                                .bg(gpui_kit::rgb(0x333333))

                                .on_click(move |_, _, _| {

                                    clicks_bg.set(clicks_bg.get() + 1);

                                }),

                        )

                        .child(

                            div()

                                .id("under-btn-top-left")

                                .debug_selector(|| "under-btn-top-left".to_string())

                                .w(px(120.))

                                .h(px(40.))

                                .bg(gpui_kit::rgb(0x444444))

                                .on_click(move |_, _, _| {

                                    clicks_fg.set(clicks_fg.get() + 1);

                                }),

                        ),

                )

                .child(modal)

        }

    }



    fn setup(cx: &mut TestAppContext) {

        cx.update(|cx: &mut App| {

            crate::load_fonts_for_test(cx);

            crate::register_test_assets(cx);

            gpui_kit::init(cx);

            crate::bind_global_keys(cx);

            crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);

        });

    }



    fn redraw(cx: &mut gpui_kit::VisualTestContext) {

        for _ in 0..4 {

            cx.update(|w, cx| crate::test_redraw(w, cx));

            cx.run_until_parked();

        }

    }



fn rendered_cursor(cx: &mut gpui_kit::VisualTestContext) -> String {

        let st = cx.cx.read(|app| app.debug_state());

        let mut out = Vec::new();

        if let Some(wins) = st["windows"].as_array() {

            for win in wins {

                if let Some(s) = win["cursor_style"].as_str() {

                    out.push(s.to_string());

                }

            }

        }

        out.first().cloned().unwrap_or_default()

    }



    #[gpui_kit::test]

fn settings_modal_occludes_background_cursor_and_clicks(cx: &mut TestAppContext) {

        setup(cx);

        let underlying_clicks = std::rc::Rc::new(std::cell::Cell::new(0));

        let clicks_clone = underlying_clicks.clone();

        let mut handle = None;

        let (view, cx) = cx.add_window_view(|w, cx| {

            let app = cx.new(|cx| PrimeAgentApp::new(w, cx));

            handle = Some(app);

            ModalCursorHarness { app: handle.clone().unwrap(), underlying_clicks: clicks_clone }

        });

        let app_entity = handle.unwrap();

        app_entity.update(cx, |a, app_cx| { a.settings_open = false; app_cx.notify(); });

        redraw(cx);



        // 1) Baseline: hover near underlying text when modal is closed.

        cx.simulate_mouse_move(point(px(30.), px(20.)), None, gpui_kit::Modifiers::default());

        redraw(cx);

        let _cursor_before = rendered_cursor(cx);



        // 2) Open settings modal and hover over backdrop / underlying text area.

        app_entity.update(cx, |a, app_cx| { a.settings_open = true; app_cx.notify(); });

        redraw(cx);

        assert!(cx.debug_bounds("settings-backdrop").is_some(), "modal backdrop rendered");

        assert!(cx.debug_bounds("settings-modal-box").is_some(), "modal box rendered");



        cx.simulate_mouse_move(point(px(30.), px(20.)), None, gpui_kit::Modifiers::default());

        redraw(cx);

        let cursor_on_backdrop = rendered_cursor(cx);

        assert_eq!(cursor_on_backdrop, "Arrow", "cursor must be Arrow over modal backdrop, not IBeam");



        // Click outside modal (top-left on backdrop, away from centered 820x620 modal box).

        let under_btn_b = cx.debug_bounds("under-btn-bg").expect("underlying bg button rendered");

        let target = point(under_btn_b.origin.x + px(5.), under_btn_b.origin.y + px(5.));

        cx.simulate_click(target, gpui_kit::Modifiers::default());

        cx.run_until_parked();

        assert_eq!(underlying_clicks.get(), 0, "clicking modal backdrop must NOT pass through to underlying buttons");

        assert!(!app_entity.read_with(cx, |a, _| a.settings_open), "clicking backdrop closes settings modal");



        // Re-open and click inside modal box: must NOT close modal via backdrop and must NOT trigger underlying buttons.

        app_entity.update(cx, |a, app_cx| { a.settings_open = true; app_cx.notify(); });

        redraw(cx);

        let box_b = cx.debug_bounds("settings-modal-box").unwrap();

        let inner_pt = point(box_b.origin.x + box_b.size.width / 2.0, box_b.origin.y + box_b.size.height / 2.0);

        cx.simulate_click(inner_pt, gpui_kit::Modifiers::default());

        cx.run_until_parked();

        assert_eq!(underlying_clicks.get(), 0, "clicking modal box must not hit underlying controls");

        assert!(app_entity.read_with(cx, |a, _| a.settings_open), "clicking inside modal box keeps it open");

        let _ = view;

    }



    #[gpui_kit::test]

    fn settings_modal_blocks_ibeam_cursor_over_underlying_text_point(cx: &mut TestAppContext) {

        setup(cx);

        let underlying_clicks = std::rc::Rc::new(std::cell::Cell::new(0));

        let clicks_clone = underlying_clicks.clone();

        let mut handle = None;

        let (_view, cx) = cx.add_window_view(|w, cx| {

            let app = cx.new(|cx| PrimeAgentApp::new(w, cx));

            handle = Some(app.clone());

            ModalCursorHarness { app, underlying_clicks: clicks_clone }

        });

        let app_entity = handle.unwrap();

        app_entity.update(cx, |a, app_cx| { a.settings_open = false; app_cx.notify(); });

        redraw(cx);



        // Hover directly on the underlying SelectableText glyphs (top-left origin).

        cx.simulate_mouse_move(point(px(50.), px(8.)), None, gpui_kit::Modifiers::default());

        redraw(cx);

        let cursor_before = rendered_cursor(cx);

        eprintln!("cursor_before over text = {}", cursor_before);



        // Open settings modal, keep pointer over exact same underlying text point.

        app_entity.update(cx, |a, app_cx| { a.settings_open = true; app_cx.notify(); });

        redraw(cx);

        cx.simulate_mouse_move(point(px(50.), px(8.)), None, gpui_kit::Modifiers::default());

        redraw(cx);

        let cursor_with_modal = rendered_cursor(cx);

        assert_eq!(cursor_with_modal, "Arrow", "settings modal must override IBeam cursor to Arrow (cursor_before={})", cursor_before);

    }

}



fn parse_hex_channel(hex: &str, start: usize) -> u32 {
    hex.get(start..start + 2)
        .and_then(|s| u32::from_str_radix(s, 16).ok())
        .unwrap_or(0)
}

fn parse_hex_nibble(hex: &str, idx: usize) -> u32 {
    hex.get(idx..idx + 1)
        .and_then(|s| u32::from_str_radix(s, 16).ok())
        .map(|n| n * 17)
        .unwrap_or(0)
}

fn backdrop_for_bg(bg_base: &str, accent: gpui_kit::Hsla) -> gpui_kit::Hsla {
    let bg = bg_base.trim().trim_start_matches('#');
    let luma = if bg.is_ascii() && bg.len() >= 6 {
        let r = parse_hex_channel(bg, 0) as f32;
        let g = parse_hex_channel(bg, 2) as f32;
        let b = parse_hex_channel(bg, 4) as f32;
        0.2126 * r + 0.7152 * g + 0.0722 * b
    } else if bg.is_ascii() && (bg.len() == 3 || bg.len() == 4) {
        let r = parse_hex_nibble(bg, 0) as f32;
        let g = parse_hex_nibble(bg, 1) as f32;
        let b = parse_hex_nibble(bg, 2) as f32;
        0.2126 * r + 0.7152 * g + 0.0722 * b
    } else {
        parse_hex_channel(bg, 0) as f32
    };
    let mut c: gpui_kit::Hsla = if luma > 140.0 {
        accent // Soft accent-tinted frosted veil in light mode
    } else {
        gpui_kit::rgb(0x000000).into()
    };
    c.a = 0.55;
    c
}

fn backdrop_for_theme(p: &ThemePalette) -> gpui_kit::Hsla {
    backdrop_for_bg(&p.bg_base, p.c(&p.accent))
}





#[cfg(test)]

mod i18n_catalog_tests {

    use std::collections::BTreeSet;



    fn flat_string_keys_and_nonempty(json_text: &str) -> BTreeSet<String> {

        let val: serde_json::Value = serde_json::from_str(json_text).expect("valid JSON");

        fn walk(v: &serde_json::Value, prefix: &str, out: &mut BTreeSet<String>) {

            match v {

                serde_json::Value::Object(map) => {

                    for (k, child) in map {

                        let full = if prefix.is_empty() { k.clone() } else { format!("{}.{}", prefix, k) };

                        walk(child, &full, out);

                    }

                }

                serde_json::Value::String(s) => {

                    assert!(!s.trim().is_empty(), "empty value for {}", prefix);

                    assert!(!s.contains('·'), "middle dot forbidden in value for {}", prefix);

                    out.insert(prefix.to_string());

                }

                _ => panic!("non-string leaf at {}", prefix),

            }

        }

        let mut set = BTreeSet::new();

        walk(&val, "", &mut set);

        set

    }



    #[test]

    fn embedded_en_and_zh_catalogs_are_symmetric_and_nonempty() {

        let en_set = flat_string_keys_and_nonempty(include_str!("../../locales/en.json"));

        let zh_set = flat_string_keys_and_nonempty(include_str!("../../locales/zh-CN.json"));

        assert_eq!(en_set, zh_set, "en and zh-CN key sets must be 100% symmetric");

        assert!(en_set.len() >= 400, "expected expanded catalog, got {}", en_set.len());

        let (missing, extra) = crate::i18n::catalog_key_diff("zh-CN");

        assert!(missing.is_empty() && extra.is_empty(), "runtime diff: {:?} {:?}", missing, extra);

    }



    #[test]

    fn key_settings_sidebar_and_status_translations_resolve_in_zh_and_en() {

        let cases = [

            ("settings.title", "Settings", "设置"),

            ("settings.tab.general", "General", "常规"),

            ("settings.tab.appearance", "Appearance", "外观"),

            ("settings.tab.model", "Model", "模型"),

            ("settings.tab.agents", "Agents", "Agent"),

            ("settings.tab.daemons", "Daemons", "守护进程"),

            ("settings.tab.layout", "Layout", "布局"),

            ("settings.tab.shortcuts", "Shortcuts", "快捷键"),

            ("common.save", "Save", "保存"),

            ("common.cancel", "Cancel", "取消"),

            ("common.apply", "Apply", "应用"),

            ("common.reset", "Reset", "重置"),

            ("common.refresh", "Refresh", "刷新"),

            ("common.reload", "Reload", "重新加载"),

            ("common.open", "Open", "打开"),

            ("common.close", "Close", "关闭"),

            ("common.delete", "Delete", "删除"),

            ("common.rename", "Rename", "重命名"),

            ("common.export", "Export", "导出"),

            ("settings.real.bridge_status", "Bridge connection status", "桥接连接状态"),

            ("settings.real.refresh_daemons", "Refresh daemons", "刷新守护进程"),

            ("settings.real.reload_settings", "Reload settings.json", "重新加载 settings.json"),

            ("settings.real.scope_active_only", "Active daemon only", "仅当前活跃守护进程"),

            ("settings.real.scope_all_daemons", "All daemons", "所有守护进程"),

            ("sidebar.new_session", "New session", "新建会话"),

            ("sidebar.workspaces", "Workspaces", "工作区"),

            ("sidebar.status_connected", "connected", "已连接"),

            ("activity.esc_to_stop", "Esc to stop", "按 Esc 停止"),

            ("composer.steer", "Steer", "立即引导"),

            ("composer.queue", "Queue", "排队发送"),

        ];

        for (key, en_val, zh_val) in cases {

            assert_eq!(crate::i18n::tr_in_locale("en", key), Some(en_val), "en mismatch for {}", key);

            assert_eq!(crate::i18n::tr_in_locale("zh-CN", key), Some(zh_val), "zh-CN mismatch for {}", key);

        }

    }

    #[test]
    fn shortcut_combo_formats_per_platform() {
        use super::fmt_shortcut_combo_for;
        use crate::platform::TargetOs;
        assert_eq!(fmt_shortcut_combo_for("Ctrl+Shift+P / Ctrl+K", TargetOs::Windows), "Ctrl+Shift+P / Ctrl+K");
        assert_eq!(fmt_shortcut_combo_for("Ctrl+Shift+P / Ctrl+K", TargetOs::Linux), "Ctrl+Shift+P / Ctrl+K");
        assert_eq!(fmt_shortcut_combo_for("Ctrl+Shift+P / Ctrl+K", TargetOs::MacOs), "Cmd+Shift+P / Cmd+K");
        assert_eq!(fmt_shortcut_combo_for("Alt+D / Alt+Shift+D", TargetOs::MacOs), "Option+D / Option+Shift+D");
        assert_eq!(fmt_shortcut_combo_for("Alt+1 / 2 / 3", TargetOs::MacOs), "Option+1 / 2 / 3");
        assert_eq!(fmt_shortcut_combo_for("Esc", TargetOs::MacOs), "Esc");
    }

}

#[cfg(test)]
mod backdrop_hex_unit_tests {
    use super::*;

    #[test]
    fn backdrop_for_bg_handles_short_malformed_and_unicode_without_panic() {
        let accent: gpui_kit::Hsla = gpui_kit::rgb(0x3b82f6).into();
        for bad in ["", "#", "#a", "#fff", "#000", "#日本語", "not-a-color", "#000000", "#ffffff"] {
            let c = backdrop_for_bg(bad, accent);
            assert!((c.a - 0.55).abs() < 0.001, "alpha must be 0.55 for {bad:?}");
        }
        let light_6 = backdrop_for_bg("#ffffff", accent);
        let light_3 = backdrop_for_bg("#fff", accent);
        let dark_6 = backdrop_for_bg("#0a0a0a", accent);
        let dark_3 = backdrop_for_bg("#000", accent);
        assert_eq!(light_6, light_3, "3-char light hex must match 6-char light hex");
        assert_eq!(dark_6, dark_3, "3-char dark hex must match 6-char dark hex");
        assert_ne!(light_6, dark_6, "light and dark backdrops should differ");
    }
}

