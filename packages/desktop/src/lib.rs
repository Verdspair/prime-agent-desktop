pub mod protocol;
pub mod bridge_client;
pub mod bridge_state;
mod app;
mod icons;
mod mock;
mod state;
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




use gpui_kit::{App, AppContext, Application, WindowOptions, px};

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
    let dir = std::path::Path::new("assets/fonts");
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
        cx.text_system().add_fonts(fonts).expect("Failed to load Maple Mono fonts");
    }
}


use gpui_kit::actions;
actions!(prime_agent_gui, [
    ToggleSettings, PresetFocus, PresetCommand, PresetDebug, CycleThemeGlobal,
    ToggleSidebar, SplitRight, SplitDown, ClosePaneGlobal, UndoCloseGlobal, EscapeGlobal
]);

thread_local! {
    pub static MAIN_APP: std::cell::RefCell<Option<gpui_kit::WeakEntity<state::PrimeAgentApp>>> = const { std::cell::RefCell::new(None) };
}

fn with_main_app<F: Fn(&mut state::PrimeAgentApp, &mut gpui_kit::Context<state::PrimeAgentApp>)>(f: F, cx: &mut App) {
    let handle = MAIN_APP.with(|m| m.borrow().clone());
    if let Some(h) = handle {
        h.update(cx, |this, cx| f(this, cx)).ok();
    }
}

pub fn bind_global_keys(cx: &mut App) {
    cx.bind_keys([
        gpui_kit::KeyBinding::new("ctrl-,", ToggleSettings, None),
        gpui_kit::KeyBinding::new("alt-1", PresetFocus, None),
        gpui_kit::KeyBinding::new("alt-2", PresetCommand, None),
        gpui_kit::KeyBinding::new("alt-3", PresetDebug, None),
        gpui_kit::KeyBinding::new("ctrl-shift-t", CycleThemeGlobal, None),
        gpui_kit::KeyBinding::new("alt-/", ToggleSidebar, None),
        gpui_kit::KeyBinding::new("alt-d", SplitRight, None),
        gpui_kit::KeyBinding::new("alt-shift-d", SplitDown, None),
        gpui_kit::KeyBinding::new("ctrl-w", ClosePaneGlobal, None),
        gpui_kit::KeyBinding::new("ctrl-alt-z", UndoCloseGlobal, None),
        gpui_kit::KeyBinding::new("escape", EscapeGlobal, None),
    ]);
    cx.on_action(|_: &ToggleSettings, cx| with_main_app(|this, cx| { this.settings_open = !this.settings_open; cx.notify(); }, cx));
    cx.on_action(|_: &PresetFocus, cx| with_main_app(|this, cx| this.apply_preset(0, cx), cx));
    cx.on_action(|_: &PresetCommand, cx| with_main_app(|this, cx| this.apply_preset(1, cx), cx));
    cx.on_action(|_: &PresetDebug, cx| with_main_app(|this, cx| this.apply_preset(2, cx), cx));
    cx.on_action(|_: &CycleThemeGlobal, cx| with_main_app(|this, cx| this.cycle_theme(cx), cx));
    cx.on_action(|_: &ToggleSidebar, cx| with_main_app(|this, cx| this.toggle_sidebar_real(cx), cx));
    cx.on_action(|_: &SplitRight, cx| with_main_app(|this, cx| this.split_focus_pane(true, cx), cx));
    cx.on_action(|_: &SplitDown, cx| with_main_app(|this, cx| this.split_focus_pane(false, cx), cx));
    cx.on_action(|_: &ClosePaneGlobal, cx| with_main_app(|this, cx| this.close_focus_pane_real(cx), cx));
    cx.on_action(|_: &UndoCloseGlobal, cx| with_main_app(|this, cx| this.restore_preset_layout_real(cx), cx));
    cx.on_action(|_: &EscapeGlobal, cx| with_main_app(|this, cx| this.handle_escape_real(cx), cx));
}

pub fn run_native() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("PANIC {:?}: {}", info.location(), info);
        let _ = std::fs::write(std::env::temp_dir().join("prime-agent-desktop-panic.log"), &msg);
        eprintln!("{}", msg);
    }));
    let app = gpui_kit::application();
    app.with_assets(gpui_kit::assets::Assets).run(move |cx| {
        load_fonts(cx);
        register_external_assets(cx);
        gpui_kit::init(cx);
        bind_global_keys(cx);
        gpui_kit::component::theme::Theme::change(gpui_kit::component::theme::ThemeMode::Dark, None, cx);
        let bounds = gpui_kit::Bounds { origin: gpui_kit::point(px(40.), px(40.)), size: gpui_kit::size(px(1360.), px(840.)) };
        let options = WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui_kit::TitlebarOptions {
                title: Some("Prime Agent".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            inactive_frame_interval: None,
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            let app_view = cx.new(|cx| state::PrimeAgentApp::new(window, cx));
            MAIN_APP.with(|m| *m.borrow_mut() = Some(app_view.downgrade()));
            cx.new(|cx| gpui_kit::component::Root::new(app_view, window, cx))
        }).detach();
        cx.activate(true);
    });
}

#[cfg(feature = "test-support")]
pub fn load_fonts_for_test(cx: &mut App) { load_fonts(cx); }

#[cfg(feature = "test-support")]
pub fn register_test_assets(cx: &mut App) { register_external_assets(cx); }

#[cfg(all(test, feature = "test-support"))]
mod e2e_tests;

#[cfg(feature = "test-support")]
pub fn test_redraw(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.refresh();
    window.draw(cx).clear(cx);
}
