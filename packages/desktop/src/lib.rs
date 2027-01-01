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

thread_local! {
    pub static MAIN_APP: std::cell::RefCell<Option<gpui_kit::WeakEntity<state::PrimeAgentApp>>> = const { std::cell::RefCell::new(None) };
}

fn with_main_app<F: FnOnce(&mut state::PrimeAgentApp, &mut gpui_kit::Context<state::PrimeAgentApp>)>(f: F, cx: &mut App) {
    let handle = MAIN_APP.with(|m| m.borrow().clone());
    if let Some(h) = handle {
        h.update(cx, |this, cx| f(this, cx)).ok();
    }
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
        // Dismiss overlays strictly top-down BEFORE ever aborting a running agent, and always
        // notify + refresh windows whenever an overlay or state changes.
        let mut consumed = false;
        let mut restore_focus = false;
        with_main_app(|this, wcx| {
            // 1. Active pane drag
            if this.escape_pane_dock(wcx) {
                consumed = true;
            }
            // 2. Topmost overlays / modals (strictly top-down)
            else if crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some()) {
                crate::components::image_view::close_image_modal(wcx);
                consumed = true;
                restore_focus = true;
            } else if crate::components::rename_modal::rename_modal_is_open() {
                crate::components::rename_modal::close_rename_modal(wcx);
                consumed = true;
                restore_focus = true;
            } else if crate::components::session_manager_modal::is_session_manager_open() {
                crate::components::session_manager_modal::close_session_manager(wcx);
                consumed = true;
                restore_focus = true;
            } else if crate::components::background_tasks_panel::is_background_tasks_panel_open() {
                crate::components::background_tasks_panel::set_background_tasks_panel_open(false);
                consumed = true;
                restore_focus = true;
            } else if crate::components::command_palette::command_palette_is_open() {
                crate::components::command_palette::set_command_palette_open(false);
                consumed = true;
                restore_focus = true;
            } else if crate::components::session_tree_view::session_tree_view_is_open()
                || crate::components::session_tree_view::session_fork_view_is_open()
            {
                let (tree_handled, closed) = crate::components::session_tree_view::handle_session_tree_escape(wcx);
                consumed = tree_handled;
                restore_focus = closed;
            } else if crate::components::workspace_picker::is_workspace_picker_open() {
                crate::components::workspace_picker::set_workspace_picker_open(false, wcx);
                consumed = true;
                restore_focus = true;
            } else if crate::components::context_card::context_card_is_open() {
                crate::components::context_card::set_context_card_open(false);
                consumed = true;
                restore_focus = true;
            } else if crate::components::verbosity_pill::is_verbosity_menu_open() {
                crate::components::verbosity_pill::set_verbosity_menu_open(false);
                consumed = true;
                restore_focus = true;
            } else if crate::components::chat_search::active_chat_search_leaf().is_some() {
                crate::components::chat_search::close_active_chat_search(wcx);
                consumed = true;
                restore_focus = true;
            } else if crate::components::daemon_manager_panel::cancel_daemon_alias_edit() {
                // Cancel inline daemon alias edit inside Settings without closing Settings.
                consumed = true;
            } else if this.settings_open {
                this.settings_open = false;
                consumed = true;
                restore_focus = true;
            } else if this.heartbeat_panel_open {
                this.heartbeat_panel_open = false;
                consumed = true;
                restore_focus = true;
            } else if this.open_dropdown.is_some()
                || crate::components::model_selector::is_model_selector_open()
                || crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
            {
                this.open_dropdown = None;
                crate::components::composer::close_model_dropdown_state();
                consumed = true;
            } else if this.sidebar_menu.is_some() {
                this.sidebar_menu = None;
                consumed = true;
            } else if this.zoomed_leaf.is_some() {
                this.zoomed_leaf = None;
                consumed = true;
            }
            // 3. Clear active chat text selection if any
            else if crate::components::chat_interaction::active_selection_text().is_some() {
                crate::components::chat_interaction::clear_selection_public();
                consumed = true;
            }
            // 4. Running agent -> interrupt (abort) on Escape when no overlay is open
            else {
                let idx = this.focus_agent_idx.min(this.sessions.len().saturating_sub(1));
                let running = this.sessions.get(idx).map(|s| s.status == crate::mock::AgentStatus::Running).unwrap_or(false);
                if running {
                    this.abort_agent(idx, wcx);
                    consumed = true;
                }
            }
            if consumed {
                wcx.notify();
            }
        }, cx);
        if consumed {
            cx.refresh_windows();
            if restore_focus {
                crate::components::composer::request_composer_focus(cx);
            }
        } else {
            cx.propagate();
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
    gpui_kit::open_window(options, cx, |window, cx| {
        #[cfg(target_os = "windows")]
        apply_native_window_branding(window);
        let app_view = cx.new(|cx| state::PrimeAgentApp::new(window, cx));
        MAIN_APP.with(|m| *m.borrow_mut() = Some(app_view.downgrade()));
        app_view
    })
    .detach();
}

pub fn run_native() {
    install_crash_panic_hook();
    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            state::clear_window_input_caches_for_reopen();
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
