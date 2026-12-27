use gpui_kit::{
    div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, Window, WindowControlArea,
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
        pub fn PostMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
        pub fn SendMessageW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
    }
    const WM_SYSCOMMAND: u32 = 0x0112;
    const SC_MAXIMIZE: usize = 0xF030;
    const SC_RESTORE: usize = 0xF120;
    const SC_MINIMIZE: usize = 0xF020;

    pub fn is_maximized(hwnd: *mut c_void) -> bool {
        unsafe { IsZoomed(hwnd) != 0 }
    }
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

#[cfg(target_os = "windows")]
fn window_is_zoomed(window: &gpui_kit::Window) -> bool {
    use raw_window_handle::HasWindowHandle;
    if let Ok(wh) = HasWindowHandle::window_handle(window) {
        if let raw_window_handle::RawWindowHandle::Win32(h) = wh.as_raw() {
            return win32_zoom::is_maximized(h.hwnd.get() as *mut std::ffi::c_void);
        }
    }
    false
}

#[cfg(not(target_os = "windows"))]
fn window_is_zoomed(_window: &gpui_kit::Window) -> bool { false }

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
    #[cfg(not(target_os = "windows"))]
    window.zoom_window();
}

fn toggle_zoom(_this: &mut PrimeAgentApp, _ev: &gpui_kit::ClickEvent, window: &mut Window, _cx: &mut Context<PrimeAgentApp>) {
    toggle_zoom_real(window);
}

/// Render the 36px window title bar.
///
/// Drag behavior: every non-interactive strip on this bar carries an explicit
/// `WindowControlArea::Drag` hitbox. Buttons and other clickable children do NOT
/// carry `Drag`, so their hitboxes win and clicks never start window dragging.

thread_local! { pub static MAX_STATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

fn not_windows() -> bool { !cfg!(target_os = "windows") }

pub fn render_titlebar(p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> AnyElement {
    let is_maximized_now = MAX_STATE.with(|m| m.get());
    let bg = p.c(&p.bg_sidebar);
    let border = p.c(&p.border_subtle);
    let text_secondary = p.c(&p.text_secondary);
    let icon_color = p.c(&p.text_secondary);
    let close_icon_hover = p.c(&"#ffffff");
    let hover_bg = p.c(&p.bg_hover);
    let close_hover_bg = p.c(&p.error);

    // Sidebar toggle button (interactive, therefore never a Drag area).
    let sidebar_btn = div()
        .id("titlebar-toggle-sidebar")
        .cursor_pointer()
        .w(px(30.))
        .h(px(26.))
        .ml(px(8.))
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

    // Brand label sitting inside a drag strip.
    let brand_drag = div()
        .h_full()
        .flex()
        .items_center()
        .gap(px(7.))
        .window_control_area(WindowControlArea::Drag)
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_secondary)
                .whitespace_nowrap()
                .child("Prime Agent"),
        );

    let left_cluster = div()
        .h_full()
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(sidebar_btn)
        .child(brand_drag)
        .child(
            div()
                .h_full()
                .w(px(10.))
                .window_control_area(WindowControlArea::Drag),
        );

    // Middle: clean flexible drag strip. Double-clicking empty space toggles zoom,
    // matching native Windows title bar conventions.
    let middle_drag = div()
        .flex_1()
        .h_full()
        .min_w(px(24.))
        .window_control_area(WindowControlArea::Drag)
        .on_mouse_down(MouseButton::Left, |ev, window, _cx| {
            if ev.click_count == 2 {
                toggle_zoom_real(window);
            }
        });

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
        .bg(bg)
        .border_b_1()
        .border_color(border)
        .rounded(px(0.))
        .overflow_hidden()
        .child(left_cluster)
        .child(middle_drag)
        .child(controls)
        .into_any_element()
}
