use gpui_kit::base::ElementExt as _;
use gpui_kit::{
    deferred, div, img, prelude::*, px, relative, Context, FocusHandle, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, PinchEvent, ScrollDelta,
    ScrollEvent, SharedString,
};
use std::path::PathBuf;
use crate::theme::ThemePalette;
use crate::state::PrimeAgentApp;
use crate::icons::icon;

#[derive(Clone, Debug)]
pub struct OpenImage {
    pub path: String,
    pub name: String,
    #[allow(dead_code)]
    pub dimensions: String,
    pub natural_w: f32,
    pub natural_h: f32,
}

#[derive(Clone, Debug)]
pub struct ImageViewState {
    pub image: OpenImage,
    pub zoom: f32,       // absolute zoom relative to natural pixels
    pub pan_x: f32,      // image top-left offset inside viewport
    pub pan_y: f32,
    pub dragging: bool,
    pub drag_last_x: f32,
    pub drag_last_y: f32,
}

const VP_W: f32 = 960.0;
const VP_H: f32 = 620.0;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;

fn current_vp_size() -> (f32, f32) {
    let (w, h) = VIEWPORT_SIZE.with(|s| s.get());
    (
        if w.is_finite() && w > 64.0 { w } else { VP_W },
        if h.is_finite() && h > 64.0 { h } else { VP_H },
    )
}

fn fit_view(img: &OpenImage) -> (f32, f32, f32) {
    let (vp_w, vp_h) = current_vp_size();
    let scale = (vp_w / img.natural_w).min(vp_h / img.natural_h).min(1.5);
    let disp_w = img.natural_w * scale;
    let disp_h = img.natural_h * scale;
    (scale, (vp_w - disp_w) / 2.0, (vp_h - disp_h) / 2.0)
}

/// Zoom keeping the given viewport-local anchor point fixed.
fn zoom_around(st: &mut ImageViewState, factor: f32, ax: f32, ay: f32) {
    if !factor.is_finite() || factor <= 0.0 || !st.zoom.is_finite() || st.zoom <= 0.0 {
        return;
    }
    let new_zoom = (st.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
    let k = new_zoom / st.zoom;
    st.pan_x = ax - (ax - st.pan_x) * k;
    st.pan_y = ay - (ay - st.pan_y) * k;
    st.zoom = new_zoom;
}

thread_local! {
    pub static OPEN_IMAGE_MODAL: std::cell::RefCell<Option<ImageViewState>> = const { std::cell::RefCell::new(None) };
    static LIGHTBOX_FOCUS: std::cell::RefCell<Option<FocusHandle>> = const { std::cell::RefCell::new(None) };
    static LIGHTBOX_FOCUS_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static VIEWPORT_SIZE: std::cell::Cell<(f32, f32)> = const { std::cell::Cell::new((VP_W, VP_H)) };
}

fn with_open_modal(f: impl FnOnce(&mut ImageViewState)) -> bool {
    OPEN_IMAGE_MODAL.with(|m| {
        let mut guard = m.borrow_mut();
        if let Some(mut s) = guard.take() {
            f(&mut s);
            *guard = Some(s);
            true
        } else {
            false
        }
    })
}

fn reset_modal_to_fit(s: &mut ImageViewState) {
    let (z, px_, py_) = fit_view(&s.image);
    s.zoom = z;
    s.pan_x = px_;
    s.pan_y = py_;
}

/// Parse PNG / JPEG natural dimensions from a bounded header buffer.
fn parse_image_dimensions(bytes: &[u8]) -> Option<(f32, f32)> {
    if bytes.len() >= 24 && bytes[0] == 0x89 && &bytes[1..4] == b"PNG" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((w.max(1) as f32, h.max(1) as f32));
    }
    // JPEG SOF0..SOF15 scan (skips 0xFF fill bytes and standalone markers without length)
    if bytes.len() > 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 1 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i + 1 < bytes.len() && bytes[i + 1] == 0xFF {
                i += 1;
            }
            if i + 1 >= bytes.len() {
                break;
            }
            let marker = bytes[i + 1];
            // Standalone markers (RST0..RST7, SOI, EOI, TEM) have no length field.
            if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
                i += 2;
                continue;
            }
            if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
                if i + 8 < bytes.len() {
                    let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as f32;
                    let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as f32;
                    return Some((w.max(1.0), h.max(1.0)));
                }
                break;
            }
            if i + 3 >= bytes.len() {
                break;
            }
            let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if len < 2 {
                break;
            }
            i = i.saturating_add(2 + len);
        }
    }
    None
}

/// Read PNG / JPEG natural dimensions from up to the first 64 KiB of the file (avoids full-file reads on UI click).
fn natural_size(path: &str) -> (f32, f32) {
    use std::io::Read;
    if let Ok(file) = std::fs::File::open(path) {
        let mut buf = Vec::with_capacity(4096);
        if file.take(65536).read_to_end(&mut buf).is_ok() {
            if let Some(dims) = parse_image_dimensions(&buf) {
                return dims;
            }
        }
    }
    (1600.0, 1000.0)
}

pub fn open_image_modal(path: &str, dims_label: &str) {
    let (nw, nh) = natural_size(path);
    let name = PathBuf::from(path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string());
    let image = OpenImage { path: path.to_string(), name, dimensions: dims_label.to_string(), natural_w: nw, natural_h: nh };
    let (zoom, pan_x, pan_y) = fit_view(&image);
    OPEN_IMAGE_MODAL.with(|m| *m.borrow_mut() = Some(ImageViewState {
        image, zoom, pan_x, pan_y, dragging: false, drag_last_x: 0.0, drag_last_y: 0.0,
    }));
    LIGHTBOX_FOCUS_PENDING.with(|f| f.set(true));
}

pub fn close_image_modal(cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    OPEN_IMAGE_MODAL.with(|m| *m.borrow_mut() = None);
    LIGHTBOX_FOCUS_PENDING.with(|f| f.set(false));
    cx.notify();
}

/// Compact inline thumbnail card (~128px tall), multi-image friendly.
/// Compact right-aligned thumbnail for images attached to a user prompt bubble.
/// Click opens the full-size Lightbox (same modal as `image_preview_card`).
pub fn user_attached_image_thumb(
    p: &ThemePalette,
    card_key: &str,
    path: &str,
    dimensions: &str,
) -> impl gpui_kit::IntoElement {
    let exists = std::path::Path::new(path).exists();
    let path_buf = PathBuf::from(path.to_string());
    let name = PathBuf::from(path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "image".to_string());
    let tip_name = name.clone();
    let path_c = path.to_string();
    let dims_c = dimensions.to_string();
    let is_open = OPEN_IMAGE_MODAL.with(|m| m.borrow().as_ref().map(|o| o.image.path == path).unwrap_or(false));
    let border_col = if is_open { p.c(&p.accent) } else { p.c(&p.border_subtle) };

    let inner = if exists {
        div()
            .w_full()
            .h_full()
            .child(img(path_buf).w_full().h_full().object_fit(ObjectFit::Cover))
            .into_any_element()
    } else {
        div()
            .w_full()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(p.c(&p.bg_base))
            .child(icon("image", 20., p.c(&p.text_faint)))
            .into_any_element()
    };

    div()
        .id(SharedString::from(format!("user-attached-thumb-{}", card_key)))
        .debug_selector(move || format!("user-attached-thumb-{}", card_key))
        .w(px(184.))
        .h(px(108.))
        .rounded(px(6.))
        .border_1()
        .border_color(border_col)
        .overflow_hidden()
        .cursor_pointer()
        .bg(p.c(&p.bg_card))
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(format!("View image: {}", tip_name)).build(w, cx))
        .on_click(move |_ev, _w, cx: &mut gpui_kit::App| {
            open_image_modal(&path_c, &dims_c);
            cx.refresh_windows();
        })
        .child(inner)
}

pub fn image_preview_card(
    p: &ThemePalette,
    card_key: &str,
    path: &str,
    caption: &str,
    dimensions: &str,
    _expanded: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> impl IntoElement {
    let _ = caption;
    let exists = std::path::Path::new(path).exists();
    let path_buf = PathBuf::from(path.to_string());
    let name = PathBuf::from(path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| caption.to_string());
    let path_c = path.to_string();
    let dims_c = dimensions.to_string();
    let is_open = OPEN_IMAGE_MODAL.with(|m| m.borrow().as_ref().map(|o| o.image.path == path).unwrap_or(false));
    let border_col = if is_open { p.c(&p.border_strong) } else { p.c(&p.border_subtle) };

    let preview = if exists {
        div().w_full().h(px(92.)).overflow_hidden().bg(p.c(&p.bg_base))
            .flex().items_center().justify_center()
            .child(img(path_buf).w_full().h_full().object_fit(ObjectFit::Contain))
    } else {
        div().w_full().h(px(92.)).bg(p.c(&p.bg_base))
            .flex().items_center().justify_center()
            .child(icon("image", 22., p.c(&p.text_faint)))
    };

    div()
        .id(SharedString::from(format!("img-card-{}", card_key)))
        .w(px(300.))
        .cursor_pointer()
        .rounded(px(6.))
        .bg(p.c(&p.bg_card))
        .border_1().border_color(border_col)
        .overflow_hidden()
        .flex().flex_col()
        .on_click(cx.listener(move |_this, _, _, cx| {
            open_image_modal(&path_c, &dims_c);
            cx.notify();
        }))
        .child(preview)
        .child(
            div().w_full().px_2().py_1p5().border_t_1().border_color(p.c(&p.border_subtle))
                .flex().items_center().justify_between().gap_2()
                .child(
                    div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().truncate()
                        .text_size(px(11.)).text_color(p.c(&p.text_primary))
                        .child(name)
                )
                .child(icon("eye", 12., p.c(&p.text_muted)).flex_shrink_0())
        )
}

pub fn render_image_lightbox(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> Option<gpui_kit::AnyElement> {
    let st = OPEN_IMAGE_MODAL.with(|m| m.borrow().clone())?;
    let p = app.theme().clone();
    let path_buf = PathBuf::from(&st.image.path);
    let pct_label = format!("{}%", (st.zoom * 100.0).round() as i32);
    let disp_w = st.image.natural_w * st.zoom;
    let disp_h = st.image.natural_h * st.zoom;
    let focus_handle = LIGHTBOX_FOCUS.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    });
    let fh_prepaint = focus_handle.clone();
    let hint_text = if crate::i18n::locale().starts_with("zh") {
        "滚轮缩放 | 拖拽平移 | 双击 1:1/适应"
    } else {
        "Scroll to zoom | Drag to pan | Double-click 1:1/Fit"
    };

    Some(
        deferred(
            div()
                .id("image-lightbox-root")
                .absolute()
                .inset_0()
                .occlude()
                .track_focus(&focus_handle)
                .on_prepaint(move |_bounds, window, app_cx| {
                    if LIGHTBOX_FOCUS_PENDING.with(|f| f.replace(false)) {
                        fh_prepaint.focus(window, app_cx);
                    }
                })
                .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                .capture_action(cx.listener(
                    |_this, _: &gpui_kit::component::input::Escape, _w, cx| {
                        close_image_modal(cx);
                        cx.stop_propagation();
                    },
                ))
                .capture_key_down(cx.listener(|_this, ev: &KeyDownEvent, _w, cx| {
                    let (vp_w, vp_h) = current_vp_size();
                    match ev.keystroke.key.as_str() {
                        "escape" => {
                            close_image_modal(cx);
                            cx.stop_propagation();
                        }
                        "=" | "+" => {
                            if with_open_modal(|s| zoom_around(s, 1.25, vp_w / 2.0, vp_h / 2.0)) {
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }
                        "-" => {
                            if with_open_modal(|s| zoom_around(s, 0.8, vp_w / 2.0, vp_h / 2.0)) {
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }
                        "0" => {
                            if with_open_modal(reset_modal_to_fit) {
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }
                        _ => {}
                    }
                }))
                .child(
                    div()
                        .id("image-lightbox-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .p(px(24.))
                        .bg(gpui_kit::hsla(0., 0., 0.04, 0.85))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                        .on_click(cx.listener(|_this, _, _, cx| close_image_modal(cx)))
                        .child(
                            div()
                                .id("image-lightbox-card")
                                .w(px(VP_W))
                                .max_w(relative(0.92))
                                .h(px(VP_H + 84.))
                                .max_h(relative(0.86))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                                .rounded(px(8.))
                                .bg(p.c(&p.bg_card))
                                .border_1()
                                .border_color(p.c(&p.border_strong))
                                .shadow_lg()
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                // Header: name + natural size + close
                                .child(
                                    div()
                                        .w_full()
                                        .flex_shrink_0()
                                        .px_3()
                                        .py_2()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .child(icon("image", 13., p.c(&p.text_secondary)))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .truncate()
                                                        .text_size(px(12.))
                                                        .text_color(p.c(&p.text_primary))
                                                        .child(st.image.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_size(px(11.))
                                                        .text_color(p.c(&p.text_muted))
                                                        .child(format!(
                                                            "{} × {} px",
                                                            st.image.natural_w as u32,
                                                            st.image.natural_h as u32
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .id("image-lightbox-close")
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .px_2()
                                                .py_1()
                                                .rounded(px(4.))
                                                .bg(p.c(&p.bg_hover))
                                                .tooltip(crate::i18n_gpui::tr_tooltip("common.close"))
                                                .on_click(cx.listener(|_this, _, _, cx| close_image_modal(cx)))
                                                .child(icon("x", 14., p.c(&p.text_primary))),
                                        ),
                                )
                                // Viewport: wheel zoom to cursor, drag to pan, pinch to zoom, double click 1:1/fit
                                .child(
                                    div()
                                        .id("image-viewport")
                                        .w_full()
                                        .flex_1()
                                        .min_h_0()
                                        .relative()
                                        .overflow_hidden()
                                        .bg(p.c(&p.bg_base))
                                        .cursor(gpui_kit::CursorStyle::OpenHand)
                                        .on_scroll(cx.listener(|_this, ev: &ScrollEvent, _w, cx| {
                                            let delta_y = match &ev.delta {
                                                ScrollDelta::Pixels(pt) => f32::from(pt.y),
                                                ScrollDelta::Lines(pt) => pt.y * 48.0,
                                            };
                                            if delta_y.abs() < 0.001 {
                                                return;
                                            }
                                            let step = 1.0 + (delta_y.abs() / 900.0).min(0.45);
                                            let factor = if delta_y > 0.0 { step } else { 1.0 / step };
                                            let (vp_w, vp_h) = current_vp_size();
                                            // Compute viewport-local mouse coords from window position
                                            with_open_modal(|s| {
                                                let win_pos = ev.position;
                                                let origin = ORIGIN_VP.with(|o| o.get());
                                                let ax = (f32::from(win_pos.x) - f32::from(origin.0)).clamp(0.0, vp_w);
                                                let ay = (f32::from(win_pos.y) - f32::from(origin.1)).clamp(0.0, vp_h);
                                                zoom_around(s, factor, ax, ay);
                                            });
                                            cx.stop_propagation();
                                            cx.notify();
                                        }))
                                        .on_pinch(cx.listener(|_this, ev: &PinchEvent, _w, cx| {
                                            let (vp_w, vp_h) = current_vp_size();
                                            with_open_modal(|s| {
                                                let origin = ORIGIN_VP.with(|o| o.get());
                                                let ax = (f32::from(ev.position.x) - f32::from(origin.0)).clamp(0.0, vp_w);
                                                let ay = (f32::from(ev.position.y) - f32::from(origin.1)).clamp(0.0, vp_h);
                                                zoom_around(s, (1.0 + ev.delta).max(0.5), ax, ay);
                                            });
                                            cx.stop_propagation();
                                            cx.notify();
                                        }))
                                        .on_mouse_down(MouseButton::Left, cx.listener(|_this, ev: &MouseDownEvent, _w, cx| {
                                            cx.stop_propagation();
                                            if ev.click_count == 2 {
                                                let (vp_w, vp_h) = current_vp_size();
                                                // Toggle 100% natural size vs Fit
                                                with_open_modal(|s| {
                                                    if (s.zoom - 1.0).abs() < 0.02 {
                                                        reset_modal_to_fit(s);
                                                    } else {
                                                        let f = 1.0 / s.zoom;
                                                        zoom_around(s, f, vp_w / 2.0, vp_h / 2.0);
                                                    }
                                                });
                                                cx.notify();
                                                return;
                                            }
                                            with_open_modal(|s| {
                                                s.dragging = true;
                                                s.drag_last_x = f32::from(ev.position.x);
                                                s.drag_last_y = f32::from(ev.position.y);
                                            });
                                            cx.notify();
                                        }))
                                        .on_mouse_move(cx.listener(|_this, ev: &MouseMoveEvent, _w, cx| {
                                            let mut moved = false;
                                            with_open_modal(|s| {
                                                if s.dragging {
                                                    s.pan_x += f32::from(ev.position.x) - s.drag_last_x;
                                                    s.pan_y += f32::from(ev.position.y) - s.drag_last_y;
                                                    s.drag_last_x = f32::from(ev.position.x);
                                                    s.drag_last_y = f32::from(ev.position.y);
                                                    moved = true;
                                                }
                                            });
                                            if moved {
                                                cx.stop_propagation();
                                                cx.notify();
                                            }
                                        }))
                                        .on_mouse_up(MouseButton::Left, cx.listener(|_this, _ev: &MouseUpEvent, _w, cx| {
                                            with_open_modal(|s| s.dragging = false);
                                            cx.notify();
                                        }))
                                        .on_mouse_up_out(MouseButton::Left, cx.listener(|_this, _ev: &MouseUpEvent, _w, cx| {
                                            with_open_modal(|s| s.dragging = false);
                                            cx.notify();
                                        }))
                                        .child(
                                            div()
                                                .absolute()
                                                .left(px(st.pan_x))
                                                .top(px(st.pan_y))
                                                .w(px(disp_w))
                                                .h(px(disp_h))
                                                .child(
                                                    img(path_buf)
                                                        .w(px(disp_w))
                                                        .h(px(disp_h))
                                                        .object_fit(ObjectFit::Contain),
                                                ),
                                        )
                                        // Bounds probe canvas: tracks live viewport origin and responsive dimensions
                                        .child(
                                            div()
                                                .absolute()
                                                .inset_0()
                                                .child(
                                                    gpui_kit::canvas(
                                                        |bounds: gpui_kit::Bounds<gpui_kit::Pixels>, _w, _cx| {
                                                            (
                                                                bounds.origin.x,
                                                                bounds.origin.y,
                                                                f32::from(bounds.size.width),
                                                                f32::from(bounds.size.height),
                                                            )
                                                        },
                                                        |_, (ox, oy, vw, vh), _w, _cx| {
                                                            ORIGIN_VP.with(|o| o.set((ox, oy)));
                                                            if vw > 64.0 && vh > 64.0 {
                                                                VIEWPORT_SIZE.with(|s| s.set((vw, vh)));
                                                            }
                                                        },
                                                    )
                                                    .w_full()
                                                    .h_full(),
                                                ),
                                        ),
                                )
                                // Bottom toolbar: - | pct (reset) | + | 1:1 | fit | hints
                                .child(
                                    div()
                                        .w_full()
                                        .flex_shrink_0()
                                        .px_3()
                                        .py_1p5()
                                        .border_t_1()
                                        .border_color(p.c(&p.border_subtle))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .child(tool_btn(
                                                    "z-out",
                                                    "minus",
                                                    p.c(&p.bg_hover),
                                                    cx,
                                                    |_, cx| {
                                                        let (vp_w, vp_h) = current_vp_size();
                                                        with_open_modal(|s| {
                                                            zoom_around(s, 0.8, vp_w / 2.0, vp_h / 2.0)
                                                        });
                                                        cx.notify();
                                                    },
                                                    p.c(&p.text_primary),
                                                ))
                                                .child(
                                                    div()
                                                        .id("zoom-pct-reset")
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded(px(4.))
                                                        .bg(p.c(&p.bg_hover))
                                                        .on_click(cx.listener(|_this, _, _, cx| {
                                                            with_open_modal(reset_modal_to_fit);
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            div()
                                                                .w(px(46.))
                                                                .text_size(px(11.))
                                                                .text_color(p.c(&p.text_primary))
                                                                .flex()
                                                                .justify_center()
                                                                .child(pct_label),
                                                        ),
                                                )
                                                .child(tool_btn(
                                                    "z-in",
                                                    "plus",
                                                    p.c(&p.bg_hover),
                                                    cx,
                                                    |_, cx| {
                                                        let (vp_w, vp_h) = current_vp_size();
                                                        with_open_modal(|s| {
                                                            zoom_around(s, 1.25, vp_w / 2.0, vp_h / 2.0)
                                                        });
                                                        cx.notify();
                                                    },
                                                    p.c(&p.text_primary),
                                                ))
                                                .child(
                                                    div()
                                                        .id("zoom-100")
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded(px(4.))
                                                        .bg(p.c(&p.bg_hover))
                                                        .on_click(cx.listener(|_this, _, _, cx| {
                                                            let (vp_w, vp_h) = current_vp_size();
                                                            with_open_modal(|s| {
                                                                let f = 1.0 / s.zoom;
                                                                zoom_around(s, f, vp_w / 2.0, vp_h / 2.0);
                                                            });
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(px(11.))
                                                                .text_color(p.c(&p.text_secondary))
                                                                .child("1:1"),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .id("zoom-fit")
                                                        .cursor_pointer()
                                                        .px_2()
                                                        .py_1()
                                                        .rounded(px(4.))
                                                        .bg(p.c(&p.bg_hover))
                                                        .on_click(cx.listener(|_this, _, _, cx| {
                                                            with_open_modal(reset_modal_to_fit);
                                                            cx.notify();
                                                        }))
                                                        .child(
                                                            div()
                                                                .text_size(px(11.))
                                                                .text_color(p.c(&p.text_secondary))
                                                                .child("Fit"),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(10.5))
                                                .text_color(p.c(&p.text_muted))
                                                .child(hint_text),
                                        ),
                                ),
                        ),
                ),
        )
        .with_priority(140)
        .into_any_element(),
    )
}

fn tool_btn<F>(id: &str, ic: &str, bg: gpui_kit::Hsla, cx: &mut Context<PrimeAgentApp>, f: F, fg: gpui_kit::Hsla) -> impl IntoElement
where F: Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static {
    div().id(SharedString::from(id.to_string())).cursor_pointer().px_2().py_1().rounded(px(4.)).bg(bg)
        .on_click(cx.listener(move |this, _, _, cx| f(this, cx)))
        .child(icon(ic, 13., fg))
}

thread_local! {
    pub static ORIGIN_VP: std::cell::Cell<(gpui_kit::Pixels, gpui_kit::Pixels)> = const { std::cell::Cell::new((gpui_kit::px(0.), gpui_kit::px(0.))) };
}

#[cfg(test)]
mod image_view_tests {
    use super::*;

    #[test]
    fn parse_image_dimensions_handles_png_and_jpeg_fill_bytes() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(parse_image_dimensions(&png), Some((640.0, 480.0)));

        // JPEG with SOI + 0xFF fill bytes + RST0 standalone marker + SOF0 (800x600)
        let jpeg = vec![
            0xFF, 0xD8,
            0xFF, 0xFF, 0xD0,
            0xFF, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x02, 0x58, 0x03, 0x20, 0x01,
        ];
        assert_eq!(parse_image_dimensions(&jpeg), Some((800.0, 600.0)));
        assert_eq!(parse_image_dimensions(&[0xFF, 0xD8, 0xFF]), None);
    }

    #[test]
    fn zoom_around_guards_non_finite_or_zero_factor() {
        let mut st = ImageViewState {
            image: OpenImage { path: String::new(), name: String::new(), dimensions: String::new(), natural_w: 100.0, natural_h: 100.0 },
            zoom: 1.0, pan_x: 10.0, pan_y: 20.0, dragging: false, drag_last_x: 0.0, drag_last_y: 0.0,
        };
        zoom_around(&mut st, f32::NAN, 50.0, 50.0);
        zoom_around(&mut st, 0.0, 50.0, 50.0);
        assert_eq!((st.zoom, st.pan_x, st.pan_y), (1.0, 10.0, 20.0));
    }
}
