//! GPUI integration glue for `i18n.rs`.
//!
//! Place beside `src/i18n.rs` (for example `src/i18n_gpui.rs`), then add in `src/lib.rs`:
//! ```rust,ignore
//! pub mod i18n;
//! pub mod i18n_gpui;
//! ```
//! This file depends on `gpui-kit` (the project's GPUI facade) and `serde_json`.

thread_local! {
    static I18N_PREFS_QUEUE: std::cell::RefCell<Vec<(String, serde_json::Value)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn pending_i18n_queue() -> &'static std::thread::LocalKey<std::cell::RefCell<Vec<(String, serde_json::Value)>>> {
    &I18N_PREFS_QUEUE
}

pub fn drain_i18n_prefs_rpcs() -> Vec<(String, serde_json::Value)> {
    I18N_PREFS_QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

use crate::i18n;
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::{AnyView, App, Context, Entity, SharedString, Window};

/// GPUI global notified whenever the language changes.
/// Views that read `cx.global::<LocaleGeneration>()` (or `observe_global`) re-render on locale change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocaleGeneration(pub u64);

impl gpui_kit::Global for LocaleGeneration {}

/// Call once inside `Application::run(|cx| { ... })` after `gpui_kit::init(cx)` and before opening windows.
/// Loads embedded dictionaries, applies persisted `language` pref from `gui-desktop-prefs.json`,
/// and aligns `gpui-component`'s own built-in strings (`rust-i18n`) with the active locale.
pub fn init_locale(cx: &mut App) {
    i18n::init();
    let resolved = i18n::locale();
    gpui_kit::component::set_locale(resolved);
    cx.set_global(LocaleGeneration(1));
}

/// Current epoch, incremented on every locale switch (handy for cache invalidation).
pub fn generation() -> u64 {
    cx_generation_peek()
}

fn cx_generation_peek() -> u64 {
    // Safe fallback if `set_locale` has never been called in an App context.
    PENDING_GENERATION.with(|g| g.get())
}

thread_local! {
    static PENDING_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

fn next_generation() -> u64 {
    PENDING_GENERATION.with(|g| {
        let next = g.get().saturating_add(1);
        g.set(next);
        next
    })
}

/// Switch UI language immediately without restarting and persist the preference.
///
/// `pref` accepts `"system"`, `"en"`, `"zh-CN"`, `"zh-TW"`, or any loaded external locale tag.
/// Returns the resolved effective locale tag (for example `"zh-CN"`).
pub fn switch_language(pref: &str, cx: &mut App) -> &'static str {
    let resolved = i18n::set_locale(pref);
    apply_after_set(pref, resolved, cx);
    resolved
}

fn apply_after_set(pref: &str, resolved: &'static str, cx: &mut App) {
    // 1. Sync gpui-component's built-in translations (`Dialog.ok`, `Dialog.cancel`, `Select.placeholder`, etc.).
    //    `gpui_component::set_locale` calls `rust_i18n::set_locale` (verified in gpui-component 1.1.0 `src/lib.rs`).
    gpui_kit::component::set_locale(resolved);

    // 2. Persist to desktop preferences:
    //    - Immediate local atomic write to `gui-desktop-prefs.json` (offline-safe, read on next startup).
    //    - Bridge RPC `desktop.prefs.set` so the gui-host hub (`session-daemon-hub.ts`) also persists it via `mergeDesktopPrefs`.
    // Local atomic write (offline-safe, immediate on next startup).
    let _ = i18n::persist_language_pref_local(pref);
    // Best-effort live bridge RPC via BridgeController::send_rpc (same transport used by session RPCs).
    // Queue RPC to be sent by app render pump (never nest `MAIN_APP.update` inside a view click listener, which double-leases `PrimeAgentApp`!).
    pending_i18n_queue().with(|q| q.borrow_mut().push(("desktop.prefs.set".to_string(), serde_json::json!({ "key": "language", "value": pref }))));

    // 3. Notify global observers and force all windows to redraw on the next frame.
    //    In GPUI 0.3 (`gpui-pre`), `refresh_windows()` sets `window.refreshing = true` for every window,
    //    which bypasses `ViewElement` paint caches (`!window.refreshing` check in `gpui/src/elements/view.rs`).
    cx.set_global(LocaleGeneration(next_generation()));
    cx.refresh_windows();
}

/// Render-time placeholder sync for a single-line `InputState` (or any `InputBaseState`).
///
/// Modelled directly on `gpui-component/src/setting/settings.rs:880`:
/// "`set_placeholder` notifies, so only write on a change."
/// Call this in `render` right before creating `Input::new(&state)`:
///
/// ```rust,ignore
/// i18n_gpui::sync_input_placeholder(&input_entity, "sidebar.filter_placeholder", window, cx);
/// div().child(Input::new(&input_entity))
/// ```
/// Even for `InputState` entities cached in `thread_local!` or modal structs (rename modal, palette search,
/// model selector search), re-rendering after `cx.refresh_windows()` checks and updates the placeholder in place.
pub fn sync_input_placeholder(
    entity: &Entity<InputState>,
    key: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let expected: SharedString = SharedString::from(i18n::tr(key));
    // `placeholder()` on `InputBaseState` returns `&SharedString`.
    if entity.read(cx).presentation().placeholder() != &expected {
        entity.update(cx, |input, cx| {
            input.set_placeholder(expected, window, cx);
        });
    }
}

/// Render-time placeholder sync for a multi-line `TextareaState` (for example the composer input).
pub fn sync_textarea_placeholder(
    entity: &Entity<TextareaState>,
    key: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let expected: SharedString = SharedString::from(i18n::tr(key));
    if entity.read(cx).presentation().placeholder() != &expected {
        entity.update(cx, |input, cx| {
            input.set_placeholder(expected, window, cx);
        });
    }
}

/// Tooltip builder closure that always evaluates `i18n::tr(key)` when the tooltip view renders.
///
/// Why `Tooltip::element` instead of `Tooltip::new(text)`?
/// `gpui_component::Tooltip::build` creates an `Entity<Tooltip>` stored in `ActiveTooltip` as an `AnyView`.
/// With `Tooltip::new("literal")` (or `Tooltip::new(tr(key))`), the translated `Text` is stored inside the
/// `Tooltip` struct, so `window.refresh()` re-renders the entity with the OLD cached string.
/// With `Tooltip::element(move |_, _| i18n::tr(key))`, `Tooltip::render` calls the builder closure every render
/// (`gpui-component/src/tooltip.rs`: `TooltipContext::Element(ref builder) => this.child(builder(window, cx))`),
/// so even a tooltip currently visible on screen refreshes its text after `cx.refresh_windows()`.
///
/// Usage with GPUI's `StatefulInteractiveElement::tooltip` (used throughout this repo):
/// ```rust,ignore
/// .tooltip(i18n_gpui::tr_tooltip("sidebar.workspaces_tip"))
/// ```
pub fn tr_tooltip(key: &'static str) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |window, cx| Tooltip::element(move |_, _| i18n::tr(key)).build(window, cx)
}

/// Same as `tr_tooltip`, but with interpolation evaluated at tooltip render time via a closure.
/// The closure is shared via `Rc`, so the inner closure still satisfies `Fn(...) + 'static` without moving `make_text`.
pub fn tr_tooltip_with<F>(make_text: F) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static
where
    F: Fn() -> String + 'static,
{
    let rc = std::rc::Rc::new(make_text);
    move |window, cx| {
        let inner = rc.clone();
        Tooltip::element(move |_, _| inner()).build(window, cx)
    }
}

/// Self-contained Language selector block for Settings (Appearance tab, right under Theme palette).
/// Uses plain GPUI `div()` buttons (same visual pattern as `segment_group` in `settings_real.rs`), so it needs
/// no private helpers from `settings_real.rs` and compiles standalone once dropped into a `render` method.
pub fn render_language_selector(
    cx: &mut Context<crate::state::PrimeAgentApp>,
    colors: LanguageSelectorColors,
) -> gpui_kit::Div {
    use gpui_kit::{div, px};

    let current_pref = i18n::preference();
    let sys_label = i18n::tr_fmt("settings.appearance.language_system", &[("locale", i18n::system_locale())]);
    let options: [(String, String); 3] = [
        ("system".to_string(), sys_label),
        ("en".to_string(), "English".to_string()),
        ("zh-CN".to_string(), "简体中文".to_string()),
    ];

    let mut row = div().flex().flex_row().flex_wrap().gap_1p5();
    for (idx, (val, label)) in options.iter().enumerate() {
        let active = current_pref.eq_ignore_ascii_case(val);
        let bg = if active { colors.accent_soft } else { colors.bg_base };
        let border = if active { colors.accent } else { colors.border_subtle };
        let fg = if active { colors.accent } else { colors.text_secondary };
        let val_for_cb = val.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("settings-language-opt-{}", idx)))
                .debug_selector(move || format!("settings-language-opt-{}", idx))
                .cursor_pointer()
                .px_2p5()
                .h(px(28.))
                .rounded(px(4.))
                .border_1()
                .border_color(border)
                .bg(bg)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(fg)
                .on_click(cx.listener(move |_this, _, _window, cx| {
                    switch_language(&val_for_cb, cx);
                }))
                .child(label.clone()),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(colors.text_primary)
                .child(i18n::tr("settings.appearance.language")),
        )
        .child(row)
        .child(
            div()
                .text_size(px(10.5))
                .text_color(colors.text_muted)
                .child(i18n::tr("settings.appearance.language_desc")),
        )
}

/// Plain color bundle so callers can map either `PaletteColors` or `RealColors` in 4 lines.
#[derive(Clone, Copy)]
pub struct LanguageSelectorColors {
    pub accent: gpui_kit::Hsla,
    pub accent_soft: gpui_kit::Hsla,
    pub bg_base: gpui_kit::Hsla,
    pub border_subtle: gpui_kit::Hsla,
    pub text_primary: gpui_kit::Hsla,
    pub text_secondary: gpui_kit::Hsla,
    pub text_muted: gpui_kit::Hsla,
}

/// Optional external JSON hot-reload tick for development: call every ~2 seconds from an existing timer.
pub fn tick_dev_hot_reload(cx: &mut App) {
    if i18n::reload_external_if_changed() {
        gpui_kit::component::set_locale(i18n::locale());
        cx.set_global(LocaleGeneration(next_generation()));
        cx.refresh_windows();
    }
}


/// Variant of `sync_input_placeholder` for render functions whose signature only exposes
/// `cx: &mut Context<...>` (for example `render_composer` in `src/components/composer.rs`).
/// Resolves the first live window handle from `cx` to satisfy `set_placeholder`'s `&mut Window` parameter.
pub fn sync_textarea_placeholder_any_window(
    entity: &Entity<TextareaState>,
    key: &str,
    cx: &mut App,
) {
    let expected: SharedString = SharedString::from(i18n::tr(key));
    if entity.read(cx).presentation().placeholder() == &expected {
        return;
    }
    // Defer so `handle.update` runs in `flush_effects()` after any active `render()` / dispatch
    // returns its `Window` back into `cx.windows` (GPUI 0.3.0 removes the active window during render).
    let target = entity.clone();
    cx.defer(move |app_cx| {
        if target.read(app_cx).presentation().placeholder() == &expected {
            return;
        }
        for handle in app_cx.windows() {
            if handle
                .update(app_cx, |_, window, wcx| {
                    target.update(wcx, |state, state_cx| {
                        state.set_placeholder(expected.clone(), window, state_cx);
                    });
                })
                .is_ok()
            {
                break;
            }
        }
    });
}
