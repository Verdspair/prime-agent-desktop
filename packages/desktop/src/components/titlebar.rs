use gpui_kit::{
    div, prelude::*, px, AnyElement, Context, Decorations, FontWeight, MouseButton, Pixels, Window,
    WindowControlArea,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

#[cfg(target_os = "windows")]
mod win32_zoom {
    use std::ffi::c_void;
    #[link(name = "user32")]
    extern "system" {
        pub fn IsZoomed(hwnd: *mut c_void) -> i32;
        pub fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    }
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_MAXIMIZE: usize = 0xF030;
    const SC_RESTORE: usize = 0xF120;

    pub fn toggle(hwnd: *mut c_void) {
        // Use SendMessageW WM_SYSCOMMAND so DefWindowProc updates WINDOWPLACEMENT & sends WM_SIZE synchronously to GPUI
        unsafe {
            if IsZoomed(hwnd) != 0 {
                SendMessageW(hwnd, WM_SYSCOMMAND, SC_RESTORE, 0);
            } else {
                SendMessageW(hwnd, WM_SYSCOMMAND, SC_MAXIMIZE, 0);
            }
        }
    }
}

fn start_window_move_real(window: &Window) {
    #[cfg(all(not(target_os = "windows"), not(test)))]
    window.start_window_move();
    #[cfg(any(target_os = "windows", test))]
    let _ = window;
}

fn toggle_zoom_real(window: &mut gpui_kit::Window) {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::HasWindowHandle;
        if let Ok(wh) = HasWindowHandle::window_handle(window) {
            if let raw_window_handle::RawWindowHandle::Win32(h) = wh.as_raw() {
                win32_zoom::toggle(h.hwnd.get() as *mut std::ffi::c_void);
                window.refresh();
                return;
            }
        }
    }
    #[cfg(all(not(target_os = "windows"), not(test)))]
    window.zoom_window();
    #[cfg(all(not(target_os = "windows"), test))]
    let _ = window;
}

fn titlebar_double_click_real(window: &mut gpui_kit::Window) {
    #[cfg(all(target_os = "macos", not(test)))]
    window.titlebar_double_click();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos"), not(test)))]
    window.zoom_window();
    #[cfg(any(target_os = "windows", test))]
    let _ = window;
}

fn toggle_zoom(_this: &mut PrimeAgentApp, _ev: &gpui_kit::ClickEvent, window: &mut Window, _cx: &mut Context<PrimeAgentApp>) {
    toggle_zoom_real(window);
}

thread_local! {
    pub static MAX_STATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TITLEBAR_DRAG_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn not_windows() -> bool { !cfg!(target_os = "windows") }

/// On macOS (paired with `app_owns_titlebar_drag: true` in `WindowOptions`) and Linux CSD,
/// start moving the window only once pointer drag actually begins, and dispatch double-clicks
/// via `window.titlebar_double_click()` (macOS) or `window.zoom_window()` (Linux).
/// Never attached on Windows, where native `HTCAPTION` (`WindowControlArea::Drag`) handles both.
fn attach_non_windows_drag(el: gpui_kit::Stateful<gpui_kit::Div>) -> gpui_kit::Stateful<gpui_kit::Div> {
    el.on_mouse_down_out(|_ev, _window, _cx| {
        TITLEBAR_DRAG_ARMED.with(|f| f.set(false));
    })
    .on_mouse_down(MouseButton::Left, |ev, window, _cx| {
        if ev.click_count == 1 {
            TITLEBAR_DRAG_ARMED.with(|f| f.set(!window.default_prevented()));
        } else {
            TITLEBAR_DRAG_ARMED.with(|f| f.set(false));
        }
    })
    .on_mouse_up(MouseButton::Left, |_ev, _window, _cx| {
        TITLEBAR_DRAG_ARMED.with(|f| f.set(false));
    })
    .on_mouse_move(|ev: &gpui_kit::MouseMoveEvent, window, cx| {
        if ev.pressed_button != Some(MouseButton::Left) {
            TITLEBAR_DRAG_ARMED.with(|f| f.set(false));
            return;
        }
        if TITLEBAR_DRAG_ARMED.with(|f| f.replace(false)) {
            cx.stop_active_drag(window);
            start_window_move_real(window);
        }
    })
    .on_click(|ev, window, _cx| {
        if ev.click_count() == 2 {
            TITLEBAR_DRAG_ARMED.with(|f| f.set(false));
            titlebar_double_click_real(window);
        }
    })
}

fn macos_left_inset(is_fullscreen: bool) -> Pixels {
    if is_fullscreen {
        px(8.)
    } else {
        px(78.)
    }
}

fn should_show_window_controls(os: crate::platform::TargetOs, decorations: Decorations) -> bool {
    match os {
        crate::platform::TargetOs::Windows => true,
        crate::platform::TargetOs::MacOs => false,
        crate::platform::TargetOs::Linux => matches!(decorations, Decorations::Client { .. }),
    }
}

/// Render the 36px window title bar.
///
/// Drag behavior: every non-interactive strip on this bar carries an explicit
/// `WindowControlArea::Drag` hitbox. Buttons and other clickable children do NOT
/// carry `Drag`, so their hitboxes win and clicks never start window dragging.
/// On Windows, HTCAPTION drag strips toggle maximize/restore natively on double-click.
/// On macOS (`app_owns_titlebar_drag: true`) and Linux CSD, drag starts on mouse-move
/// after left press and double-click dispatches `titlebar_double_click()` / `zoom_window()`.
pub fn render_titlebar(p: &ThemePalette, window: &Window, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let is_maximized_now = MAX_STATE.with(|m| m.get());
    let show_window_controls = should_show_window_controls(
        crate::platform::current_os(),
        window.window_decorations(),
    );
    let mac_left_pad = if cfg!(target_os = "macos") {
        Some(macos_left_inset(window.is_fullscreen()))
    } else {
        None
    };
    let bg = p.c(&p.bg_sidebar);
    let border = p.c(&p.border_subtle);
    let text_secondary = p.c(&p.text_secondary);
    let icon_color = p.c(&p.text_secondary);
    let hover_bg = p.c(&p.bg_hover);
    let close_hover_bg = p.c(&p.error);

    // Sidebar toggle button (interactive, therefore never a Drag area).
    let sidebar_btn = div()
        .id("titlebar-toggle-sidebar")
        .cursor_pointer()
        .w(px(30.))
        .h(px(26.))
        .when(!cfg!(target_os = "macos"), |d| d.ml(px(8.)))
        .mr(px(8.))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .rounded(px(4.))
        .hover({
            let bg = hover_bg;
            move |s| s.bg(bg)
        })
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.sidebar_open = !this.sidebar_open;
            cx.notify();
        }))
        .child(icon("panel-left", 14., icon_color));

    // Brand label sitting inside a drag strip. Native HTCAPTION handles both drag and
    // double-click maximize/restore via WM_NCLBUTTONDBLCLK -> DefWindowProc on Windows.
    let brand_drag = div()
        .id("titlebar-brand-drag")
        .debug_selector(|| "titlebar-brand-drag".to_string())
        .h_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(px(7.))
        .window_control_area(WindowControlArea::Drag)
        .when(not_windows(), attach_non_windows_drag)
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_secondary)
                .whitespace_nowrap()
                .truncate()
                .child("Prime Agent Desktop"),
        );

    let left_cluster = div()
        .h_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .child(sidebar_btn)
        .child(brand_drag)
        .child(
            div()
                .id("titlebar-brand-spacer")
                .h_full()
                .w(px(10.))
                .flex_shrink_0()
                .window_control_area(WindowControlArea::Drag)
                .when(not_windows(), attach_non_windows_drag),
        );

    // Middle: clean flexible drag strip. On Windows, WindowControlArea::Drag maps to
    // HTCAPTION, and gpui_platform_windows handle_nc_mouse_down_msg returns None for
    // HTCAPTION on WM_NCLBUTTONDBLCLK so DefWindowProcW toggles maximize/restore once.
    // On macOS (`app_owns_titlebar_drag: true`) and Linux CSD, drag/double-click are
    // handled cleanly via `attach_non_windows_drag`.
    let middle_drag = div()
        .id("titlebar-middle-drag")
        .debug_selector(|| "titlebar-middle-drag".to_string())
        .flex_1()
        .h_full()
        .min_w(px(24.))
        .window_control_area(WindowControlArea::Drag)
        .when(not_windows(), attach_non_windows_drag);

    // Right: window control buttons (40x36 hit targets, adjacent, zero gap).
        let minimize_btn = div()
        .id("win-btn-minimize")
        .cursor_pointer()
        .w(px(40.))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .hover({ let bg = hover_bg; move |s| s.bg(bg) })
        .when(cfg!(target_os = "windows"), |d| d.window_control_area(WindowControlArea::Min))
        .when(not_windows(), |d| d.on_click(cx.listener(|_this, _ev, window, _cx| window.minimize_window())))
        .child(icon("minus", 14., icon_color));

    let maximize_btn = div()
        .id("win-btn-maximize")
        .cursor_pointer()
        .w(px(40.))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .hover({ let bg = hover_bg; move |s| s.bg(bg) })
        .when(cfg!(target_os = "windows"), |d| d.window_control_area(WindowControlArea::Max))
        .when(not_windows(), |d| d.on_click(cx.listener(toggle_zoom)))
        .child(icon(if is_maximized_now { "restore" } else { "square" }, 12., icon_color));

    let close_btn = div()
        .id("win-btn-close")
        .cursor_pointer()
        .w(px(40.))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .hover({ let bg = close_hover_bg; move |s| s.bg(bg) })
        .when(cfg!(target_os = "windows"), |d| d.window_control_area(WindowControlArea::Close))
        .when(not_windows(), |d| d.on_click(cx.listener(|_this, _ev, window, _cx| window.remove_window())))
        .child(icon("x", 14., icon_color));

let controls = div()
        .h_full()
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(minimize_btn)
        .child(maximize_btn)
        .child(close_btn);

    div()
        .id("app-titlebar")
        .w_full()
        .h(px(36.))
        .flex()
        .flex_row()
        .items_center()
        .when_some(mac_left_pad, |d, pad| d.pl(pad))
        .bg(bg)
        .border_b_1()
        .border_color(border)
        .rounded(px(0.))
        .overflow_hidden()
        .child(left_cluster)
        .child(middle_drag)
        .when(show_window_controls, |d| d.child(controls))
        .into_any_element()
}

#[cfg(test)]
mod titlebar_platform_tests {
    use super::*;
    use crate::platform::TargetOs;

    #[test]
    fn macos_traffic_light_inset_respects_fullscreen() {
        assert_eq!(macos_left_inset(false), px(78.));
        assert_eq!(macos_left_inset(true), px(8.));
    }

    #[test]
    fn window_controls_visibility_matches_platform_and_decorations() {
        let csd = Decorations::Client { tiling: Default::default() };
        assert!(should_show_window_controls(TargetOs::Windows, Decorations::Server));
        assert!(should_show_window_controls(TargetOs::Windows, csd));
        assert!(!should_show_window_controls(TargetOs::MacOs, Decorations::Server));
        assert!(!should_show_window_controls(TargetOs::MacOs, csd));
        assert!(!should_show_window_controls(TargetOs::Linux, Decorations::Server));
        assert!(should_show_window_controls(TargetOs::Linux, csd));
    }
}

#[cfg(all(test, feature = "test-support"))]
mod titlebar_e2e_tests {
    use super::*;
    use gpui_kit::{point, MouseButton, TestAppContext};

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    fn redraw(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..3 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn titlebar_drag_areas_cover_brand_and_middle_without_double_toggle(cx: &mut TestAppContext) {
        setup(cx);
        let (_app_entity, cx) = cx.add_window_view(|window, cx| {
            PrimeAgentApp::new(window, cx)
        });
        redraw(cx);

        let mid = cx.debug_bounds("titlebar-middle-drag").expect("middle drag strip rendered");
        let brand = cx.debug_bounds("titlebar-brand-drag").expect("brand drag strip rendered");
        assert!(mid.size.width > px(50.), "middle drag strip should span flexible titlebar space");
        assert!(brand.size.width > px(10.), "brand drag strip should be rendered");

        // Simulate double-click (click_count 1 then 2) on middle_drag and brand_drag.
        // On Windows these strips are HTCAPTION (WindowControlArea::Drag) and no longer have a
        // manual on_mouse_down zoom handler, so dispatching clicks must NOT hit raw HWND / zoom
        // paths (which unimplemented!() panics on TestWindow if invoked).
        let mid_pt = point(mid.origin.x + px(20.), mid.origin.y + px(18.));
        cx.simulate_event(gpui_kit::MouseDownEvent {
            position: mid_pt, button: MouseButton::Left, modifiers: Default::default(),
            click_count: 1, first_mouse: false,
        });
        cx.simulate_event(gpui_kit::MouseUpEvent {
            position: mid_pt, button: MouseButton::Left, modifiers: Default::default(), click_count: 1,
        });
        cx.simulate_event(gpui_kit::MouseDownEvent {
            position: mid_pt, button: MouseButton::Left, modifiers: Default::default(),
            click_count: 2, first_mouse: false,
        });
        cx.simulate_event(gpui_kit::MouseUpEvent {
            position: mid_pt, button: MouseButton::Left, modifiers: Default::default(), click_count: 1,
        });
        redraw(cx);
        assert!(cx.debug_bounds("titlebar-middle-drag").is_some());

        let brand_pt = point(brand.origin.x + px(10.), brand.origin.y + px(18.));
        cx.simulate_event(gpui_kit::MouseDownEvent {
            position: brand_pt, button: MouseButton::Left, modifiers: Default::default(),
            click_count: 2, first_mouse: false,
        });
        cx.simulate_event(gpui_kit::MouseUpEvent {
            position: brand_pt, button: MouseButton::Left, modifiers: Default::default(), click_count: 1,
        });
        redraw(cx);
        assert!(cx.debug_bounds("titlebar-brand-drag").is_some());
    }
}
