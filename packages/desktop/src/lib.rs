pub mod platform;
#[cfg(test)]
pub mod ipc;
pub mod split_interaction;
pub mod diagnostics;
pub mod tile_ops;
pub mod agent_gui;
pub mod protocol;
pub mod bridge_client;
pub mod i18n;
pub mod i18n_gpui;
pub mod bridge_state;
pub mod thinking_levels;
pub mod ui_orchestrator;
mod app;
mod icons;
mod mock;
mod state;
pub mod workspace_placeholder;
mod theme;
mod components;
mod layout;

include!(concat!(env!("OUT_DIR"), "/bundled_assets.rs"));

pub fn global_scroll_handle(key: &str) -> gpui_kit::ScrollHandle {
    thread_local! {
        static MAP: std::cell::RefCell<std::collections::HashMap<String, gpui_kit::ScrollHandle>> = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    MAP.with(|m| {
        let mut g = m.borrow_mut();
        if let Some(h) = g.get(key) { return h.clone(); }
        let h = gpui_kit::ScrollHandle::new();
        g.insert(key.to_string(), h.clone());
        h
    })
}

pub fn bundled_assets_vec() -> &'static Vec<(String, String)> {
    static VEC: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    VEC.get_or_init(|| BUNDLED_ASSETS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

use gpui_kit::{App, AppContext, WindowOptions, px};

pub struct ThemeRegistry(pub Vec<theme::ThemePalette>);
impl gpui_kit::Global for ThemeRegistry {}
impl ThemeRegistry {
    pub fn preset_list(cx: &App) -> Vec<theme::ThemePalette> { cx.global::<ThemeRegistry>().0.clone() }
}

fn register_external_assets(cx: &mut App) {
    let mut themes = Vec::new();
    for (key, content) in BUNDLED_ASSETS {
        if let Some(name) = key.strip_prefix("icons/") {
            if let Some(stem) = name.strip_suffix(".svg") {
                icons::register_svg(stem, content.as_bytes().to_vec());
            }
        } else if key.starts_with("themes/") && key.ends_with(".json") {
            if let Some(pal) = icons::load_theme_json(content) {
                themes.push(pal);
            }
        }
    }
    themes.sort_by_key(|t| match t.name.as_str() { "Neutral Graphite" => 0, "Warm Slate" => 1, "Cool Abyss" => 2, "Trans Aurora" => 3, "Trans Kawaii" => 4, _ => 5 });
    cx.set_global(ThemeRegistry(themes));
}

fn load_fonts(cx: &mut App) {
    use std::borrow::Cow;
    let dir = crate::platform::resolve_assets_dir()
        .map(|assets| assets.join("fonts"))
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| std::path::PathBuf::from("assets/fonts"));
    let mut fonts = Vec::new();
    for name in ["MapleMono-NF-CN-Regular.ttf", "MapleMono-NF-CN-Bold.ttf", "MapleMono-NF-CN-SemiBold.ttf", "MapleMono-NF-CN-Italic.ttf"] {
        let p = dir.join(name);
        if let Ok(bytes) = std::fs::read(&p) {
            // Leak once at startup so GPUI can own Cow<'static>
            let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
            fonts.push(Cow::Borrowed(leaked));
        }
    }
    if !fonts.is_empty() {
        if let Err(e) = cx.text_system().add_fonts(fonts) {
            crate::diagnostics::append_event_log("fonts", &format!("Failed to load Maple Mono fonts: {}", e));
        }
    }
}

use gpui_kit::actions;
actions!(prime_agent_gui, [
    ToggleSettings, PresetFocus, PresetCommand, PresetDebug, CycleThemeGlobal,
    ToggleSidebar, SplitRight, SplitDown, ClosePaneGlobal, UndoCloseGlobal, EscapeGlobal,
    OrchVerbosity, OrchHeartbeatPanel, OrchModelDropdown, OrchCommandPalette, OrchClosePane,
    Quit, Hide, HideOthers, ShowAll, Minimize, Zoom, CloseWindow, ToggleFullScreen,
    NewSession, OpenWorkspace
]);

static MAIN_WINDOW_OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn try_begin_main_window_open() -> bool {
    MAIN_WINDOW_OPENING
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_ok()
}

fn finish_main_window_open() {
    MAIN_WINDOW_OPENING.store(false, std::sync::atomic::Ordering::Release);
}

thread_local! {
    pub static MAIN_APP: std::cell::RefCell<Option<gpui_kit::WeakEntity<state::PrimeAgentApp>>> = const { std::cell::RefCell::new(None) };
    /// Captures whether any composer input had an active IME composition (`marked_text`)
    /// at the moment an `escape` keystroke arrived, before `Input::Escape` unmarks and propagates.
    static IME_ESCAPE_GUARD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn with_main_app<F: FnOnce(&mut state::PrimeAgentApp, &mut gpui_kit::Context<state::PrimeAgentApp>)>(f: F, cx: &mut App) {
    let handle = MAIN_APP.with(|m| m.borrow().clone());
    if let Some(h) = handle {
        h.update(cx, |this, cx| f(this, cx)).ok();
    }
}

fn any_composer_input_composing_with_app(this: &state::PrimeAgentApp, cx: &App) -> bool {
    this.composer.input.read(cx).is_composing()
        || this.composer_inputs.values().any(|inp| inp.read(cx).is_composing())
}

fn any_composer_input_composing_global(cx: &App) -> bool {
    MAIN_APP.with(|m| {
        m.borrow()
            .as_ref()
            .and_then(|w| w.upgrade())
            .map(|e| any_composer_input_composing_with_app(e.read(cx), cx))
            .unwrap_or(false)
    })
}

fn cancel_active_composer_history(this: &mut state::PrimeAgentApp) -> Option<(String, String)> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(focused) = crate::agent_gui::focused_pane_id(this) {
        if !focused.is_empty() {
            candidates.push(focused);
        }
    }
    if let Some(primary) = this.primary_conversation_leaf_id() {
        if !primary.is_empty() && !candidates.iter().any(|k| k == &primary) {
            candidates.push(primary);
        }
    }
    if let Some(draft_leaf) = this.composer_draft_leaf.as_deref() {
        if !draft_leaf.is_empty() && !candidates.iter().any(|k| k == draft_leaf) {
            candidates.push(draft_leaf.to_string());
        }
    }
    for k in this.composer_drafts.keys() {
        if !k.is_empty() && !candidates.iter().any(|c| c == k) {
            candidates.push(k.clone());
        }
    }
    for k in this.composer_inputs.keys() {
        if !k.is_empty() && !candidates.iter().any(|c| c == k) {
            candidates.push(k.clone());
        }
    }
    for lid in candidates {
        if let Some(draft) = crate::components::composer_history::cancel_history_browse(&lid) {
            this.composer_drafts.insert(lid.clone(), draft.clone());
            return Some((lid, draft));
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EscapeOutcome {
    DeferredToIme,
    DismissedLayer { restore_focus: bool },
    DismissedHistoryDraft { leaf_id: String, draft: String },
    AbortedAgent,
    Unhandled,
}

/// Ordered Escape dismissal pipeline: checks IME composition first, then dismisses
/// overlays/menus/dialogs/selections/composer modes strictly top-down BEFORE ever
/// allowing Escape to abort a running agent.
fn handle_escape_global_for_app(
    this: &mut state::PrimeAgentApp,
    wcx: &mut gpui_kit::Context<state::PrimeAgentApp>,
    ime_escape_hint: bool,
) -> EscapeOutcome {
    // 0. Never steal Escape or abort an agent during active IME composition (e.g. CJK candidate cancel).
    if ime_escape_hint || any_composer_input_composing_with_app(this, wcx) {
        return EscapeOutcome::DeferredToIme;
    }

    // 1. Active pane drag
    if this.escape_pane_dock(wcx) {
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }

    // 2. Topmost floating context menus / variable peek popovers
    if crate::components::markdown::link_pills::link_pill_context_menu_is_open() {
        crate::components::markdown::link_pills::close_link_pill_context_menu(wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }
    if crate::components::path_pills::path_pill_context_menu_is_open() {
        crate::components::path_pills::close_path_pill_context_menu(wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }
    if crate::components::code_vars::active_peek().is_some() {
        crate::components::code_vars::close_variable_peek();
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }
    if this.sidebar_menu.is_some() {
        this.sidebar_menu = None;
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }

    // 3. Topmost modals & extension UI dialogs (strictly top-down)
    if crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some()) {
        crate::components::image_view::close_image_modal(wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::rename_modal::rename_modal_is_open() {
        crate::components::rename_modal::close_rename_modal(wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::session_manager_modal::is_session_manager_open() {
        crate::components::session_manager_modal::close_session_manager(wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if let Some(req_id) = this.gui_ext_dialogs.first().map(|d| d.request_id.clone()) {
        crate::components::dynamic_ui::cancel_extension_ui_request(&req_id);
        this.gui_ext_dialog_deadlines.remove(&req_id);
        crate::agent_gui::tick_gui(this, wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::background_tasks_panel::is_background_tasks_panel_open() {
        crate::components::background_tasks_panel::set_background_tasks_panel_open(false);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::command_palette::command_palette_is_open() {
        crate::components::command_palette::set_command_palette_open(false);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::session_tree_view::session_tree_view_is_open()
        || crate::components::session_tree_view::session_fork_view_is_open()
    {
        let (tree_handled, closed) = crate::components::session_tree_view::handle_session_tree_escape(wcx);
        if tree_handled {
            return EscapeOutcome::DismissedLayer { restore_focus: closed };
        }
        return EscapeOutcome::Unhandled;
    }
    if crate::components::workspace_picker::is_workspace_picker_open() {
        crate::components::workspace_picker::set_workspace_picker_open(false, wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::context_card::context_card_is_open() {
        crate::components::context_card::set_context_card_open(false);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::verbosity_pill::is_verbosity_menu_open() {
        crate::components::verbosity_pill::set_verbosity_menu_open(false);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::chat_search::active_chat_search_leaf().is_some() {
        crate::components::chat_search::close_active_chat_search(wcx);
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if crate::components::daemon_manager_panel::cancel_daemon_alias_edit() {
        // Cancel inline daemon alias edit inside Settings without closing Settings.
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }
    if this.settings_open {
        this.settings_open = false;
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if this.heartbeat_panel_open {
        this.heartbeat_panel_open = false;
        return EscapeOutcome::DismissedLayer { restore_focus: true };
    }
    if this.open_dropdown.is_some()
        || crate::components::model_selector::is_model_selector_open()
        || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
    {
        this.open_dropdown = None;
        crate::components::composer::close_model_dropdown_state();
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }
    if this.zoomed_leaf.is_some() {
        this.zoomed_leaf = None;
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }

    // 4. Clear active chat text selection if any
    if crate::components::chat_interaction::active_selection_text().is_some() {
        crate::components::chat_interaction::clear_selection_public();
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }

    // 5. Composer transient modes (history browse, slash menu, Python mode) even when focus is outside Input
    if let Some((leaf_id, draft)) = cancel_active_composer_history(this) {
        return EscapeOutcome::DismissedHistoryDraft { leaf_id, draft };
    }
    if this.composer.menu_open.get() {
        this.composer.menu_open.set(false);
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }
    if this.py_mode {
        this.py_mode = false;
        return EscapeOutcome::DismissedLayer { restore_focus: false };
    }

    // 6. Defer to element-owned Escape handlers when chat context menu or sidebar filter is open
    //    so Escape never accidentally aborts a running agent.
    if crate::components::chat_interaction::context_menu_is_open_for_tests()
        || crate::components::sidebar::sidebar_filter_open_for_test()
    {
        return EscapeOutcome::Unhandled;
    }

    // 7. Running agent -> interrupt (abort) on Escape when no overlay/menu/mode/IME is active,
    //    and surface a brief toast so the user always knows Escape triggered the stop.
    let idx = this.focus_agent_idx.min(this.sessions.len().saturating_sub(1));
    let running = this
        .sessions
        .get(idx)
        .map(|s| s.status == crate::mock::AgentStatus::Running)
        .unwrap_or(false);
    if running {
        let before_toasts = this.gui_toasts.len();
        this.abort_agent(idx, wcx);
        let pushed_error = this.gui_toasts.len() > before_toasts
            && this.gui_toasts.last().map(|t| t.level == "error").unwrap_or(false);
        if !pushed_error {
            this.gui_toasts.push(crate::agent_gui::GuiToast {
                id: format!("escape-abort-toast-{}", crate::ui_orchestrator::now_ms()),
                message: "Stopping agent (Esc)...".to_string(),
                level: "info".to_string(),
                expires_at: std::time::Instant::now() + std::time::Duration::from_millis(3_000),
            });
            while this.gui_toasts.len() > 5 {
                this.gui_toasts.remove(0);
            }
        }
        return EscapeOutcome::AbortedAgent;
    }

    EscapeOutcome::Unhandled
}

pub fn bind_global_keys(cx: &mut App) {
    // GPUI 0.3 `KeyBinding::new` rejects `"secondary-..."` (os = None); use `KeyBinding::load(..., cx)`
    // so `"secondary-"` resolves via `cx.platform_info().os` (`Cmd` on macOS, `Ctrl` on Windows/Linux).
    let kb = |keys: &str, action: Box<dyn gpui_kit::Action>| -> gpui_kit::KeyBinding {
        gpui_kit::KeyBinding::load(keys, action, None, false, None, cx)
            .unwrap_or_else(|e| panic!("invalid global keybinding '{}': {:?}", keys, e))
    };
    let is_mac = cx.platform_info().is_mac();
    let mut bindings = vec![
        kb("secondary-,", Box::new(ToggleSettings)),
        kb("secondary-n", Box::new(NewSession)),
        kb("secondary-shift-t", Box::new(CycleThemeGlobal)),
        kb("secondary-shift-w", Box::new(ClosePaneGlobal)),
        kb("escape", Box::new(EscapeGlobal)),
        kb("secondary-alt-z", Box::new(UndoCloseGlobal)),
        kb("secondary-o", Box::new(OrchVerbosity)),
        kb("secondary-r", Box::new(OrchHeartbeatPanel)),
        kb("secondary-l", Box::new(OrchModelDropdown)),
        kb("secondary-shift-p", Box::new(OrchCommandPalette)),
        kb("secondary-k", Box::new(OrchCommandPalette)),
    ];
    if is_mac {
        // On macOS, register CJK-IME-safe `Cmd+...` bindings first so native menu items
        // display `Cmd` equivalents, while keeping `Alt/Option+...` aliases active.
        bindings.extend([
            kb("secondary-1", Box::new(PresetFocus)),
            kb("secondary-2", Box::new(PresetCommand)),
            kb("secondary-3", Box::new(PresetDebug)),
            kb("secondary-b", Box::new(ToggleSidebar)),
            kb("secondary-\\", Box::new(ToggleSidebar)),
            kb("secondary-d", Box::new(SplitRight)),
            kb("secondary-shift-d", Box::new(SplitDown)),
            kb("alt-1", Box::new(PresetFocus)),
            kb("alt-2", Box::new(PresetCommand)),
            kb("alt-3", Box::new(PresetDebug)),
            kb("alt-/", Box::new(ToggleSidebar)),
            kb("alt-d", Box::new(SplitRight)),
            kb("alt-shift-d", Box::new(SplitDown)),
            kb("cmd-q", Box::new(Quit)),
            kb("cmd-h", Box::new(Hide)),
            kb("cmd-alt-h", Box::new(HideOthers)),
            kb("cmd-m", Box::new(Minimize)),
            kb("cmd-w", Box::new(CloseWindow)),
            kb("ctrl-cmd-f", Box::new(ToggleFullScreen)),
        ]);
    } else {
        bindings.extend([
            kb("alt-1", Box::new(PresetFocus)),
            kb("alt-2", Box::new(PresetCommand)),
            kb("alt-3", Box::new(PresetDebug)),
            kb("alt-/", Box::new(ToggleSidebar)),
            kb("alt-d", Box::new(SplitRight)),
            kb("alt-shift-d", Box::new(SplitDown)),
            kb("secondary-1", Box::new(PresetFocus)),
            kb("secondary-2", Box::new(PresetCommand)),
            kb("secondary-3", Box::new(PresetDebug)),
            kb("secondary-b", Box::new(ToggleSidebar)),
            kb("secondary-\\", Box::new(ToggleSidebar)),
            kb("secondary-d", Box::new(SplitRight)),
            kb("secondary-shift-d", Box::new(SplitDown)),
        ]);
    }
    cx.bind_keys(bindings);

    cx.intercept_keystrokes(|ev, _window, cx| {
        let composing_on_escape =
            ev.keystroke.key.as_str() == "escape" && any_composer_input_composing_global(cx);
        IME_ESCAPE_GUARD.with(|g| g.set(composing_on_escape));
    })
    .detach();

    cx.on_action(|_: &Quit, cx| {
        cx.quit();
    });
    cx.on_action(|_: &Hide, cx| {
        cx.hide();
    });
    cx.on_action(|_: &HideOthers, cx| {
        cx.hide_other_apps();
    });
    cx.on_action(|_: &ShowAll, cx| {
        cx.unhide_other_apps();
    });
    cx.on_action(|_: &Minimize, cx| {
        cx.defer(|cx| {
            if let Some(win) = cx.active_window().or_else(|| cx.windows().into_iter().next()) {
                let _ = win.update(cx, |_, window, _| window.minimize_window());
            }
        });
    });
    cx.on_action(|_: &Zoom, cx| {
        cx.defer(|cx| {
            if let Some(win) = cx.active_window().or_else(|| cx.windows().into_iter().next()) {
                let _ = win.update(cx, |_, window, _| window.zoom_window());
            }
        });
    });
    cx.on_action(|_: &ToggleFullScreen, cx| {
        cx.defer(|cx| {
            if let Some(win) = cx.active_window().or_else(|| cx.windows().into_iter().next()) {
                let _ = win.update(cx, |_, window, _| window.toggle_fullscreen());
            }
        });
    });
    cx.on_action(|_: &CloseWindow, cx| {
        cx.defer(|cx| {
            if let Some(win) = cx.active_window().or_else(|| cx.windows().into_iter().next()) {
                let _ = win.update(cx, |_, window, _| window.remove_window());
            }
        });
    });
    cx.on_action(|_: &NewSession, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            if !crate::ui_orchestrator::any_overlay_open(this) {
                let cwd = this.sessions.get(this.focus_agent_idx).map(|s| s.cwd.clone()).unwrap_or_default();
                this.create_real_session(cwd, wcx);
                handled = true;
            }
        }, cx);
        if !handled {
            cx.propagate();
        }
    });
    cx.on_action(|_: &OpenWorkspace, cx| {
        with_main_app(|_this, wcx| {
            crate::components::workspace_picker::open_workspace_picker_on_tab(0, wcx);
        }, cx);
    });
    cx.on_action(|_: &ToggleSettings, cx| {
        let mut closed = false;
        with_main_app(|this, wcx| {
            this.settings_open = !this.settings_open;
            closed = !this.settings_open;
            wcx.notify();
        }, cx);
        if closed {
            crate::components::composer::request_composer_focus(cx);
        }
    });
    cx.on_action(|_: &PresetFocus, cx| {
        if crate::components::workspace_picker::is_workspace_picker_open() {
            crate::components::workspace_picker::switch_picker_tab_by_shortcut(0, cx);
        } else {
            let mut handled = false;
            with_main_app(|this, wcx| {
                if !crate::ui_orchestrator::any_overlay_open(this) {
                    crate::agent_gui::execute_gui_command(this, "set_layout_preset", &serde_json::json!({"preset": "focus"}), "human", wcx);
                    handled = true;
                }
            }, cx);
            if !handled { cx.propagate(); }
        }
    });
    cx.on_action(|_: &PresetCommand, cx| {
        if crate::components::workspace_picker::is_workspace_picker_open() {
            crate::components::workspace_picker::switch_picker_tab_by_shortcut(1, cx);
        } else {
            let mut handled = false;
            with_main_app(|this, wcx| {
                if !crate::ui_orchestrator::any_overlay_open(this) {
                    crate::agent_gui::execute_gui_command(this, "set_layout_preset", &serde_json::json!({"preset": "command"}), "human", wcx);
                    handled = true;
                }
            }, cx);
            if !handled { cx.propagate(); }
        }
    });
    cx.on_action(|_: &PresetDebug, cx| {
        if crate::components::workspace_picker::is_workspace_picker_open() {
            crate::components::workspace_picker::switch_picker_tab_by_shortcut(2, cx);
        } else {
            let mut handled = false;
            with_main_app(|this, wcx| {
                if !crate::ui_orchestrator::any_overlay_open(this) {
                    crate::agent_gui::execute_gui_command(this, "set_layout_preset", &serde_json::json!({"preset": "debug"}), "human", wcx);
                    handled = true;
                }
            }, cx);
            if !handled { cx.propagate(); }
        }
    });
    cx.on_action(|_: &CycleThemeGlobal, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            if !crate::ui_orchestrator::any_overlay_open(this) {
                this.cycle_theme(wcx);
                handled = true;
            }
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &ToggleSidebar, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            if !crate::ui_orchestrator::any_overlay_open(this) {
                this.toggle_sidebar_real(wcx);
                handled = true;
            }
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &SplitRight, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            if !crate::ui_orchestrator::any_overlay_open(this) {
                this.split_focus_pane(true, wcx);
                handled = true;
            }
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &SplitDown, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            if !crate::ui_orchestrator::any_overlay_open(this) {
                this.split_focus_pane(false, wcx);
                handled = true;
            }
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &ClosePaneGlobal, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            if !crate::ui_orchestrator::any_overlay_open(this) {
                this.close_focus_pane_real(wcx);
                handled = true;
            }
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &UndoCloseGlobal, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            if !crate::ui_orchestrator::any_overlay_open(this) {
                this.undo_close_leaf(wcx);
                handled = true;
            }
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &EscapeGlobal, cx: &mut gpui_kit::App| {
        // GPUI dispatches matched global keymap actions BEFORE element `on_key_down` handlers.
        // Guard against active IME composition and dismiss overlays/menus/modes strictly top-down
        // BEFORE ever aborting a running agent.
        let ime_hint = IME_ESCAPE_GUARD.with(|g| g.replace(false));
        let mut outcome = EscapeOutcome::Unhandled;
        with_main_app(|this, wcx| {
            outcome = handle_escape_global_for_app(this, wcx, ime_hint);
            if matches!(
                outcome,
                EscapeOutcome::DismissedLayer { .. }
                    | EscapeOutcome::DismissedHistoryDraft { .. }
                    | EscapeOutcome::AbortedAgent
            ) {
                wcx.notify();
            }
        }, cx);
        match outcome {
            EscapeOutcome::DismissedLayer { restore_focus } => {
                cx.refresh_windows();
                if restore_focus {
                    crate::components::composer::request_composer_focus(cx);
                }
            }
            EscapeOutcome::DismissedHistoryDraft { leaf_id, draft } => {
                // Defer window update until after the active keystroke dispatch releases the window lease.
                cx.defer(move |cx| {
                    if let Some(win) = cx.active_window().or_else(|| cx.windows().into_iter().next()) {
                        let _ = win.update(cx, |_, window, cx| {
                            let target_input = crate::components::composer::cached_leaf_input(&leaf_id).or_else(|| {
                                MAIN_APP.with(|m| {
                                    m.borrow()
                                        .as_ref()
                                        .and_then(|w| w.upgrade())
                                        .map(|e| {
                                            let app = e.read(cx);
                                            app.composer_inputs
                                                .get(&leaf_id)
                                                .cloned()
                                                .unwrap_or_else(|| app.composer.input.clone())
                                        })
                                })
                            });
                            if let Some(inp) = target_input {
                                inp.update(cx, |st, cx_in| {
                                    st.set_value(draft.clone(), window, cx_in);
                                });
                            }
                        });
                    }
                    cx.refresh_windows();
                });
            }
            EscapeOutcome::AbortedAgent => {
                cx.refresh_windows();
            }
            EscapeOutcome::DeferredToIme | EscapeOutcome::Unhandled => {
                cx.propagate();
            }
        }
    });
    cx.on_action(|_: &OrchVerbosity, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            handled = crate::ui_orchestrator::try_dispatch_named_ui_action(this, "verbosity", wcx);
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &OrchHeartbeatPanel, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            handled = crate::ui_orchestrator::try_dispatch_named_ui_action(this, "heartbeat", wcx);
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &OrchModelDropdown, cx| {
        let mut handled = false;
        with_main_app(|this, wcx| {
            handled = crate::ui_orchestrator::try_dispatch_named_ui_action(this, "model_dropdown", wcx);
        }, cx);
        if !handled { cx.propagate(); }
    });
    cx.on_action(|_: &OrchCommandPalette, cx| {
        with_main_app(|this, wcx| {
            let _ = crate::ui_orchestrator::try_dispatch_named_ui_action(this, "palette", wcx);
        }, cx);
    });
}


#[cfg(target_os = "windows")]
fn apply_native_window_branding(window: &gpui_kit::Window) {
    use raw_window_handle::HasWindowHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // Load our embedded icon (resource group id 1) with icons large & small and set on HWND directly.
    // This overrides any shared "Zed::Window" class icon registered by another GPUI process.
    static ICON_BIG: AtomicUsize = AtomicUsize::new(0);
    static ICON_SMALL: AtomicUsize = AtomicUsize::new(0);
    if let Ok(wh) = HasWindowHandle::window_handle(window) {
        if let raw_window_handle::RawWindowHandle::Win32(h) = wh.as_raw() {
            let hwnd = h.hwnd.get() as *mut std::ffi::c_void;
            unsafe {
                extern "system" {
                    fn LoadImageW(hInst: *mut std::ffi::c_void, name: *const u16, typ: u32, cx: i32, cy: i32, fuLoad: u32) -> *mut std::ffi::c_void;
                    fn SendMessageW(hwnd: *mut std::ffi::c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
                    fn SetWindowTextW(hwnd: *mut std::ffi::c_void, text: *const u16) -> i32;
                    fn GetModuleHandleW(name: *const u16) -> *mut std::ffi::c_void;
                }
                let module = GetModuleHandleW(std::ptr::null());
                let icon_big = LoadImageW(module, 1 as *const u16, 1, 32, 32, 0x0040 /* LR_SHARED */);
                let icon_small = LoadImageW(module, 1 as *const u16, 1, 16, 16, 0x0040 /* LR_SHARED */);
                if !icon_big.is_null() { ICON_BIG.store(icon_big as usize, Ordering::Relaxed); }
                if !icon_small.is_null() { ICON_SMALL.store(icon_small as usize, Ordering::Relaxed); }
                if !icon_big.is_null() { SendMessageW(hwnd, 0x0080 /* WM_SETICON */, 1 /* ICON_BIG */, icon_big as isize); }
                if !icon_small.is_null() { SendMessageW(hwnd, 0x0080 /* WM_SETICON */, 0 /* ICON_SMALL */, icon_small as isize); }
                let title: Vec<u16> = "Prime Agent Desktop\0".encode_utf16().collect();
                SetWindowTextW(hwnd, title.as_ptr());
            }
        }
    }
}

/// Install the global panic hook once (append-only crash log with location, message, thread, and backtrace).
/// Safe to call from both `main.rs` and `run_native()`: never clobbers an already-installed hook.
pub fn install_crash_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Self-healed panics inside run_guarded scopes are recorded via soft-error logs,
                // NOT into panic.log (prevents false crash history / false crash hints).
                if crate::diagnostics::in_isolated_healing_scope() {
                    let msg = crate::diagnostics::panic_payload_message(info.payload());
                    crate::diagnostics::append_event_log("self-healed", &msg);
                    return;
                }
                let msg = crate::diagnostics::format_panic_report(info);
                crate::diagnostics::record_breadcrumb("panic", &msg.lines().nth(2).unwrap_or("panic").to_string());
                crate::diagnostics::append_panic_logs(&msg);
                crate::diagnostics::handle_fatal_panic_relaunch();
            }));
        }));
    });
}

fn build_app_menus() -> Vec<gpui_kit::Menu> {
    use gpui_kit::{Menu, MenuItem, OsAction, SystemMenuType};
    use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};

    vec![
        Menu::new("Prime Agent Desktop").items(vec![
            MenuItem::action("Settings…", ToggleSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Prime Agent Desktop", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Prime Agent Desktop", Quit),
        ]),
        Menu::new("File").items(vec![
            MenuItem::action("New Session", NewSession),
            MenuItem::action("Open Workspace…", OpenWorkspace),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
            MenuItem::action("Close Pane", ClosePaneGlobal),
        ]),
        Menu::new("Edit").items(vec![
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items(vec![
            MenuItem::action("Command Palette…", OrchCommandPalette),
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::separator(),
            MenuItem::action("Split Right", SplitRight),
            MenuItem::action("Split Down", SplitDown),
            MenuItem::separator(),
            MenuItem::action("Toggle Full Screen", ToggleFullScreen),
        ]),
        Menu::new("Window").items(vec![
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
        ]),
    ]
}

fn compute_initial_window_bounds(cx: &App) -> gpui_kit::WindowBounds {
    let default_w = 1360.0_f32;
    let default_h = 840.0_f32;
    let target_size = if let Some(display) = cx.primary_display() {
        let vis = display.visible_bounds().size;
        let vis_w = f32::from(vis.width);
        let vis_h = f32::from(vis.height);
        let capped_w = default_w.min((vis_w - 40.0).max(860.0)).min(vis_w.max(320.0));
        let capped_h = default_h.min((vis_h - 40.0).max(560.0)).min(vis_h.max(240.0));
        gpui_kit::size(px(capped_w), px(capped_h))
    } else {
        gpui_kit::size(px(default_w), px(default_h))
    };
    gpui_kit::WindowBounds::centered(None, target_size, cx)
}

fn open_main_window(cx: &mut App) {
    if !try_begin_main_window_open() {
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(compute_initial_window_bounds(cx)),
        window_min_size: Some(gpui_kit::size(px(860.), px(560.))),
        app_owns_titlebar_drag: true,
        titlebar: Some(gpui_kit::TitlebarOptions {
            title: Some("Prime Agent Desktop".into()),
            appears_transparent: true,
            #[cfg(target_os = "macos")]
            traffic_light_position: Some(gpui_kit::point(px(12.), px(10.))),
            #[cfg(not(target_os = "macos"))]
            traffic_light_position: None,
        }),
        inactive_frame_interval: None,
        ..Default::default()
    };
    // `gpui_kit::open_window` wraps the returned view in `gpui_base::Root` automatically;
    // return `app_view` directly so we never create double `Root(Root(PrimeAgentApp))`.
    let open_task = gpui_kit::open_window(options, cx, |window, cx| {
        struct ResetOpeningGuard;
        impl Drop for ResetOpeningGuard {
            fn drop(&mut self) {
                finish_main_window_open();
            }
        }
        let _guard = ResetOpeningGuard;
        #[cfg(target_os = "windows")]
        apply_native_window_branding(window);
        let app_view = cx.new(|cx| state::PrimeAgentApp::new(window, cx));
        MAIN_APP.with(|m| *m.borrow_mut() = Some(app_view.downgrade()));
        app_view
    });
    cx.spawn(async move |_cx| {
        let _ = open_task.await;
        finish_main_window_open();
    })
    .detach();
}

pub fn run_native() {
    install_crash_panic_hook();
    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            state::clear_window_input_caches_for_reopen();
            crate::components::session_manager_modal::clear_palette_bridge_for_reopen();
            open_main_window(cx);
        }
        cx.activate(true);
    });
    app.run(move |cx| {
        load_fonts(cx);
        register_external_assets(cx);
        gpui_kit::init(cx);
        crate::i18n_gpui::init_locale(cx);
        crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
        crate::components::chat_search::ensure_chat_search_hotkeys(cx);
        bind_global_keys(cx);
        cx.set_menus(build_app_menus());
        cx.on_app_quit(|_cx| {
            crate::bridge_state::shutdown_bridge_children();
            async {}
        })
        .detach();
        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                MAIN_APP.with(|m| *m.borrow_mut() = None);
                state::clear_window_input_caches_for_reopen();
                crate::components::session_manager_modal::clear_palette_bridge_for_reopen();
                #[cfg(not(target_os = "macos"))]
                cx.quit();
            }
        })
        .detach();
        gpui_kit::component::theme::Theme::change(gpui_kit::component::theme::ThemeMode::Dark, None, cx);
        open_main_window(cx);
        cx.activate(true);
    });
}

#[cfg(any(test, feature = "test-support"))]
pub fn load_fonts_for_test(cx: &mut App) {
    load_fonts(cx);
    crate::i18n::init();
    let _ = crate::i18n::set_locale("en");
}

#[cfg(any(test, feature = "test-support"))]
pub fn register_test_assets(cx: &mut App) { register_external_assets(cx); }

#[cfg(all(test, feature = "test-support"))]
mod e2e_tests;

#[cfg(any(test, feature = "test-support"))]
pub fn test_redraw(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.refresh();
    window.draw(cx).clear(cx);
}

#[cfg(all(test, feature = "test-support"))]
#[path = "qa_streaming_tests.rs"]
mod qa_streaming_tests;
#[cfg(all(test, feature = "test-support"))]
#[path = "qa_spawn_cell_regress_tests.rs"]
mod qa_spawn_cell_regress_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "qa_session_switch_tests.rs"]
mod qa_session_switch_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "qa_chat_full_tests.rs"]
mod qa_chat_full_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "qa_panels_settings_tests.rs"]
mod qa_panels_settings_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "qa_pane_zoom_split_tests.rs"]
mod qa_pane_zoom_split_tests;



#[cfg(all(test, feature = "test-support"))]
#[path = "components/a11y_diag_tests.rs"]
mod a11y_diag_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "components/code_snapshot_fix_tests.rs"]
mod code_snapshot_fix_tests;

#[cfg(all(test, feature = "test-support"))]
#[path = "components/thinking_levels_tests.rs"]
mod thinking_levels_tests;

#[cfg(test)]
mod lib_reopen_and_escape_tests {
    use super::*;

    #[test]
    fn main_window_opening_guard_prevents_concurrent_reopen() {
        finish_main_window_open();
        assert!(try_begin_main_window_open(), "first reopen acquires opening guard");
        assert!(
            !try_begin_main_window_open(),
            "concurrent second reopen must be skipped while first window open is in flight"
        );
        finish_main_window_open();
        assert!(
            try_begin_main_window_open(),
            "reopen guard must release cleanly once opening finishes"
        );
        finish_main_window_open();
    }

    #[gpui_kit::test]
    fn escape_global_protects_ime_overlays_composer_modes_and_toasts_on_abort(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            register_test_assets(cx);
            gpui_kit::init(cx);
            bind_global_keys(cx);
        });

        // Attach a live TestIpcServer so we can assert whether `agent.abort` RPC was actually sent.
        let mut server = crate::ipc::test_server::TestIpcServer::bind_nonblocking("lib-esc-guard");
        let endpoint = server.endpoint().to_string();
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rec_t = received.clone();
        let stop_t = stop.clone();
        let join = std::thread::spawn(move || {
            let mut conn_opt = None;
            while !stop_t.load(std::sync::atomic::Ordering::Acquire) {
                if conn_opt.is_none() {
                    if let Ok(Some(c)) = server.try_accept() {
                        conn_opt = Some(c);
                    }
                }
                if let Some(ref mut conn) = conn_opt {
                    let msgs = conn.try_read_json_lines();
                    if !msgs.is_empty() {
                        rec_t.lock().unwrap().extend(msgs);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });

        let mut client_res = crate::bridge_client::BridgeClient::connect(&endpoint);
        for _ in 0..40 {
            if client_res.is_ok() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
            client_res = crate::bridge_client::BridgeClient::connect(&endpoint);
        }
        let client = client_res.expect("connect test BridgeClient");
        let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(crate::bridge_state::BridgeConnectionState::Connected);

        let (entity, _vcx) = cx.add_window_view(|w, cx| state::PrimeAgentApp::new(w, cx));
        let ctrl_c = ctrl.clone();
        entity.update(cx, |app, wcx| {
            app.bridge = Some(ctrl_c.clone());
            app.sessions = vec![crate::mock::AgentSessionData::new_pending("esc-test", "C:/work")];
            app.sessions[0].status = crate::mock::AgentStatus::Running;
            app.focus_agent_idx = 0;
            app.session_id_to_index.insert("act-esc".into(), 0);
            app.active_session_id = Some("act-esc".into());
            ctrl_c.session_ids.lock().unwrap().insert(0, "act-esc".into());

            // 1. Active IME composition guard must never abort the running agent.
            assert_eq!(
                handle_escape_global_for_app(app, wcx, true),
                EscapeOutcome::DeferredToIme
            );
            assert!(app.gui_toasts.is_empty());

            // 2. Open Extension UI dialog (`dynamic_ui`) cancels dialog instead of aborting agent.
            app.gui_ext_dialogs.push(crate::agent_gui::PendingExtDialog {
                request_id: "req-ext-1".into(),
                session_id: Some("act-esc".into()),
                method: "confirm".into(),
                title: "Confirm".into(),
                message: "Proceed?".into(),
                options: vec![],
            });
            assert_eq!(
                handle_escape_global_for_app(app, wcx, false),
                EscapeOutcome::DismissedLayer { restore_focus: true }
            );
            assert!(app.gui_ext_dialogs.is_empty(), "Escape must dismiss topmost extension UI dialog");

            // 3. Composer Python mode exits py_mode instead of aborting running agent.
            app.py_mode = true;
            assert_eq!(
                handle_escape_global_for_app(app, wcx, false),
                EscapeOutcome::DismissedLayer { restore_focus: false }
            );
            assert!(!app.py_mode, "Escape must exit py_mode before aborting");

            // 4. Composer slash completion menu closes instead of aborting running agent.
            app.composer.menu_open.set(true);
            assert_eq!(
                handle_escape_global_for_app(app, wcx, false),
                EscapeOutcome::DismissedLayer { restore_focus: false }
            );
            assert!(!app.composer.menu_open.get());

            // 5. Bare Escape with no IME/overlay/menu/mode aborts running agent AND shows transparent toast.
            assert_eq!(
                handle_escape_global_for_app(app, wcx, false),
                EscapeOutcome::AbortedAgent
            );
            assert!(
                app.gui_toasts.iter().any(|t| t.message.contains("Stopping agent (Esc)") && t.level == "info"),
                "Escape abort must show a brief info toast so user knows Esc triggered stop, got: {:?}",
                app.gui_toasts.iter().map(|t| &t.message).collect::<Vec<_>>()
            );
        });

        for _ in 0..80 {
            let count = received
                .lock()
                .unwrap()
                .iter()
                .filter(|v| v.get("method").and_then(serde_json::Value::as_str) == Some("agent.abort"))
                .count();
            if count >= 1 { break; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = join.join();

        let aborts = received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.get("method").and_then(serde_json::Value::as_str) == Some("agent.abort"))
            .count();
        assert_eq!(aborts, 1, "only the final bare Escape must dispatch agent.abort");
        let ext_cancels = received
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.get("method").and_then(serde_json::Value::as_str) == Some("extension_ui.respond"))
            .count();
        assert_eq!(ext_cancels, 1, "Escape on extension UI dialog must send extension_ui.respond cancel");
    }
}
