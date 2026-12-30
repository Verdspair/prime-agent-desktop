use gpui_kit::{prelude::*, div, px, Context, Window, Render, KeyDownEvent};
use crate::state::PrimeAgentApp;
use crate::components::titlebar;

#[allow(dead_code)]
pub struct ComposerCallbacks {
    pub _private: (),
}

impl Render for PrimeAgentApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::bridge_state::pump_bridge_events(self, cx);
        crate::ui_orchestrator::tick_ui_orchestrator(self, cx);
        crate::components::background_tasks_panel::pump_background_tasks_actions(self, cx);
        crate::components::app_updater::pump_app_updater(self, cx);
        crate::components::model_selector::drain_model_selector_actions(self, cx);
        for action in crate::components::rename_modal::take_rename_actions() {
            match action {
                crate::components::rename_modal::RenameModalAction::Confirm { agent_idx, new_name } => {
                    self.rename_session(agent_idx, new_name, cx);
                }
            }
        }
        crate::components::layout_profiles::drain_profile_actions(self, cx);
        crate::components::model_selector::set_model_selector_connected(self.bridge_connected);
        crate::agent_gui::tick_gui(self, cx);
        crate::components::settings_real::pump_settings_async_actions(self, cx);
        crate::components::session_manager_modal::session_mgmt_pump_tick(self, cx);
        {
            let rpcs: Vec<(String, serde_json::Value)> = crate::i18n_gpui::drain_i18n_prefs_rpcs();
            if let Some(bridge) = self.bridge.as_ref() {
                for (method, params) in rpcs {
                    bridge.send_rpc(&method, params);
                }
            }
        }
        for se in crate::components::settings_real::drain_settings_side_effects() {
            use crate::components::settings_real::SettingsSideEffect as SE;
            match se {
                SE::RefreshSidebar | SE::RefreshSessions => {
                    if let Some(ctrl) = self.bridge.as_ref() {
                        ctrl.send_rpc("sessions.list", serde_json::json!({ "refresh": true }));
                    }
                }
                SE::Toast { message, level } => {
                    let now_ms = crate::ui_orchestrator::now_ms();
                    self.gui_toasts.push(crate::agent_gui::GuiToast {
                        id: format!("settings-toast-{}", now_ms), message,
                        level: if level.is_empty() { "info".into() } else { level },
                        expires_at: std::time::Instant::now() + std::time::Duration::from_secs(5),
                    });
                }
                _ => {}
            }
        }
        if self.tick_session_loading() {
            cx.notify();
        }
        let gui_overlays = crate::agent_gui::render_overlays(self, cx);
        self.is_maximized = is_win_zoomed(_window);
        crate::components::titlebar::MAX_STATE.with(|m| m.set(self.is_maximized));
        let p = self.theme().clone();
        crate::components::rich_value::view::set_active_render_palette(&p);
        let tree = self.bundle.trees[self.preset_idx].clone();
        crate::state::prewarm_conversation_leaf_inputs(self, &tree, _window, cx);
        crate::ui_orchestrator::ensure_palette_input_in_window(_window, cx);
        self.sync_composer_draft_for_focus(_window, cx);
        let sidebar_open = self.sidebar_open;

        div()
            .size_full().overflow_hidden()
            .bg(p.c(&p.bg_window)).text_color(p.c(&p.text_primary)).font_family("Maple Mono NF CN")
            .relative()
            .flex().flex_col()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if crate::ui_orchestrator::handle_tui_keybindings(this, ev, window, cx) { return; }
                let ks0 = &ev.keystroke;
                // Cmd/Ctrl+F: if focus is inside a conversation or not inside a search input, open chat search
                if ks0.modifiers.secondary(cx) && !ks0.modifiers.shift && !ks0.modifiers.alt && ks0.key.as_str() == "f" {
                    // Open chat search on the focused conversation pane (fallback to first conversation leaf)
                    let tree_c = this.bundle.trees[this.preset_idx].clone();
                    let mut conv_ids: Vec<String> = Vec::new();
                    fn collect_convs(n: &crate::state::TileNode, out: &mut Vec<String>) {
                        match n {
                            crate::state::TileNode::Leaf { id, pane_type, .. } if matches!(pane_type, crate::state::PaneType::Conversation) => out.push(id.clone()),
                            crate::state::TileNode::Leaf { .. } => {}
                            crate::state::TileNode::Split { first, second, .. } => { collect_convs(first, out); collect_convs(second, out); }
                        }
                    }
                    collect_convs(&tree_c, &mut conv_ids);
                    if let Some(first_c) = conv_ids.first() {
                        // Only open chat search if sidebar search is not currently focused (allow sidebar Ctrl+F when user clicked sidebar)
                        crate::components::chat_search::open_chat_search(first_c, cx);
                        cx.stop_propagation();
                        return;
                    }
                }
                let ks = &ev.keystroke;
                if ks.key.as_str() == "escape" {
                    if this.escape_pane_dock(cx) {
                        cx.stop_propagation();
                        return;
                    }
                    this.handle_escape_real(cx);
                    cx.stop_propagation();
                    return;
                }
                if ks.modifiers.secondary(cx) && !ks.modifiers.alt && (ks.key == "," || ks.key.as_str() == ",") {
                    this.settings_open = !this.settings_open;
                    cx.notify();
                    return;
                }
                if ks.modifiers.alt {
                    match ks.key.as_str() {
                        "1" => { this.apply_preset(0, cx); return; }
                        "2" => { this.apply_preset(1, cx); return; }
                        "3" => { this.apply_preset(2, cx); return; }
                        "/" => { this.sidebar_open = !this.sidebar_open; cx.notify(); return; }
                        _ => {}
                    }
                }
            }))
            .child(crate::components::theme_canvas::render_theme_background_fill(&p))
            .child(titlebar::render_titlebar(&p, _window, cx))
            .when_some(crate::layout::render_error_recovery_banner(self, cx), |d, el| d.child(el))
            .when_some(crate::components::app_updater::render_update_banner(&p, cx), |d, el| d.child(el))
            .child(
                div().flex_1().w_full().min_w_0().min_h_0().overflow_hidden()
                    .flex().flex_row()
                    .when(sidebar_open, |d| {
                        d.child(
                            div()
                                .w(px(240.))
                                .h_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .min_h_0()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .w_full()
                                        .overflow_hidden()
                                        .child(render_sidebar(self, cx).into_any_element())
                                )
                                .child(crate::layout::render_bridge_status_bar(self, cx))
                        )
                    })
                    .child(
                        div().relative().flex_1().h_full().min_w_0().p_2().overflow_hidden().flex().flex_col()
                            .child(self.pane_dock.render_workspace(self, &tree, &p, cx))
                    )
            )
            .when(self.settings_open, |d| { let s_snap = self.settings.clone(); d.child(crate::components::settings::render_settings_modal(self, &s_snap, cx)) })
            .children(gui_overlays.into_iter().rev())
            .when(crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some()), |d| { if let Some(el) = crate::components::image_view::render_image_lightbox(self, cx) { d.child(el) } else { d } })
            .children(crate::ui_orchestrator::render_ui_orchestrator_overlays(self, cx))
            .when(crate::components::background_tasks_panel::is_background_tasks_panel_open(), |d| {
                d.child(crate::components::background_tasks_panel::render_background_tasks_overlay(
                    self, self.focus_agent_idx, &self.theme().clone(), cx,
                ))
            })
            .children(crate::components::chat_interaction::render_chat_context_menu(self, "", &p, cx).into_iter())
            .when(crate::components::rename_modal::rename_modal_is_open(), |d| { if let Some(el) = crate::components::rename_modal::render_rename_modal(self, cx) { d.child(el) } else { d } })
            .children(crate::components::session_manager_modal::render_session_manager_modal(_window, cx))
    }
}

fn render_sidebar(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
    crate::components::sidebar::render_sidebar(app, &app.sidebar_state, cx)
}

fn is_win_zoomed(window: &gpui_kit::Window) -> bool {
    window.is_maximized()
}


