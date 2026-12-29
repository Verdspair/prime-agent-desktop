use gpui_kit::{KeyDownEvent, prelude::*, div, px, img, FontWeight, SharedString, Context, ObjectFit, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollEvent, ScrollDelta, PinchEvent};
use std::path::PathBuf;
use crate::theme::ThemePalette;
use crate::state::PrimeAgentApp;
use crate::icons::icon;

#[derive(Clone, Debug)]
pub struct OpenImage {
    pub path: String,
    pub name: String,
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

fn fit_view(img: &OpenImage) -> (f32, f32, f32) {
    let scale = (VP_W / img.natural_w).min(VP_H / img.natural_h).min(1.5);
    let disp_w = img.natural_w * scale;
    let disp_h = img.natural_h * scale;
    (scale, (VP_W - disp_w) / 2.0, (VP_H - disp_h) / 2.0)
}

/// Zoom keeping the given viewport-local anchor point fixed.
fn zoom_around(st: &mut ImageViewState, factor: f32, ax: f32, ay: f32) {
    let new_zoom = (st.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
    let k = new_zoom / st.zoom;
    st.pan_x = ax - (ax - st.pan_x) * k;
    st.pan_y = ay - (ay - st.pan_y) * k;
    st.zoom = new_zoom;
}

thread_local! {
    pub static OPEN_IMAGE_MODAL: std::cell::RefCell<Option<ImageViewState>> = const { std::cell::RefCell::new(None) };
}

/// Read PNG / JPEG natural dimensions (minimal header parse, no extra crate).
fn natural_size(path: &str) -> (f32, f32) {
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() > 24 && &bytes[1..4] == b"PNG" {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            return (w.max(1) as f32, h.max(1) as f32);
        }
        // JPEG SOF0..SOF15 scan
        if bytes.len() > 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
            let mut i = 2;
            while i + 9 < bytes.len() {
                if bytes[i] != 0xFF { i += 1; continue; }
                let marker = bytes[i+1];
                if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
                    let h = u16::from_be_bytes([bytes[i+5], bytes[i+6]]) as f32;
                    let w = u16::from_be_bytes([bytes[i+7], bytes[i+8]]) as f32;
                    return (w.max(1.0), h.max(1.0));
                }
                let len = u16::from_be_bytes([bytes[i+2], bytes[i+3]]) as usize;
                if len < 2 { break; }
                i += 2 + len;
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
}

pub fn close_image_modal(cx: &mut gpui_kit::Context<PrimeAgentApp>) {
    OPEN_IMAGE_MODAL.with(|m| *m.borrow_mut() = None);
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
        .on_click(cx.listener(move |this, _, _, cx| {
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

    Some(
        div()
            .id("image-lightbox-root")
            .absolute().left(px(0.)).top(px(0.)).size_full()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                match ev.keystroke.key.as_str() {
                    "escape" => close_image_modal(cx),
                    "=" | "+" => OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { zoom_around(&mut s, 1.25, VP_W/2.0, VP_H/2.0); *guard = Some(s); cx.notify(); } } }),
                    "-" => OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { zoom_around(&mut s, 0.8, VP_W/2.0, VP_H/2.0); *guard = Some(s); cx.notify(); } } }),
                    "0" => OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { let (z, px_, py_) = fit_view(&s.image); s.zoom = z; s.pan_x = px_; s.pan_y = py_; *guard = Some(s); cx.notify(); } } }),
                    _ => {}
                }
            }))
            .child(
                div()
                    .id("image-lightbox-backdrop")
                    .absolute().left(px(0.)).top(px(0.)).size_full()
                    .bg(gpui_kit::hsla(0., 0., 0.04, 0.85))
                    .flex().items_center().justify_center()
                    .on_click(cx.listener(|this, _, _, cx| close_image_modal(cx)))
                    .child(
                        div()
                            .id("image-lightbox-card")
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .rounded(px(8.)).bg(p.c(&p.bg_card)).border_1().border_color(p.c(&p.border_strong))
                            .overflow_hidden().flex().flex_col()
                            // Header: name + natural size + close
                            .child(
                                div().w(px(VP_W)).px_3().py_2().flex().items_center().justify_between()
                                    .child(
                                        div().flex().items_center().gap_2().min_w_0().overflow_hidden()
                                            .child(icon("image", 13., p.c(&p.text_secondary)))
                                            .child(div().text_size(px(12.)).text_color(p.c(&p.text_primary)).child(st.image.name.clone()))
                                            .child(div().text_size(px(11.)).text_color(p.c(&p.text_muted)).child(format!("{} × {} px", st.image.natural_w as u32, st.image.natural_h as u32)))
                                    )
                                    .child(
                                        div().id("image-lightbox-close").cursor_pointer().px_2().py_1().rounded(px(4.)).bg(p.c(&p.bg_hover))
                                            .on_click(cx.listener(|this, _, _, cx| close_image_modal(cx)))
                                            .child(icon("x", 14., p.c(&p.text_primary)))
                                    )
                            )
                            // Viewport: wheel zoom to cursor, drag to pan, pinch to zoom, double click 1:1/fit
                            .child(
                                div()
                                    .id("image-viewport")
                                    .w(px(VP_W)).h(px(VP_H))
                                    .relative().overflow_hidden()
                                    .bg(p.c(&p.bg_base))
                                    .cursor(gpui_kit::CursorStyle::OpenHand)
                                    .on_scroll_wheel(cx.listener(|this, ev: &ScrollEvent, _w, cx| {
                                        let delta_y = match &ev.delta {
                                            ScrollDelta::Pixels(pt) => f32::from(pt.y),
                                            ScrollDelta::Lines(pt) => pt.y * 48.0,
                                        };
                                        if delta_y.abs() < 0.001 { return; }
                                        let factor = (1.0 + (delta_y.abs() / 900.0).min(0.45)) * if delta_y > 0.0 { 1.0 } else { 1.0 / (1.0 + (delta_y.abs() / 900.0).min(0.45)) };
                                        let factor = if delta_y > 0.0 { factor } else { 1.0 / (1.0 + (delta_y.abs() / 900.0).min(0.45)) };
                                        // Compute viewport-local mouse coords from window position
                                        OPEN_IMAGE_MODAL.with(|m| {
                                            { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() {
                                                let win_pos = ev.position;
                                                let origin = ORIGIN_VP.with(|o| o.get());
                                                let ax = (f32::from(win_pos.x) - f32::from(origin.0)).clamp(0.0, VP_W);
                                                let ay = (f32::from(win_pos.y) - f32::from(origin.1)).clamp(0.0, VP_H);
                                                zoom_around(&mut s, factor, ax, ay);
                                                *guard = Some(s);
                                            } }
                                        });
                                        cx.stop_propagation();
                                        cx.notify();
                                    }))
                                    .on_pinch(cx.listener(|this, ev: &PinchEvent, _w, cx| {
                                        OPEN_IMAGE_MODAL.with(|m| {
                                            { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() {
                                                let origin = ORIGIN_VP.with(|o| o.get());
                                                let ax = (f32::from(ev.position.x) - f32::from(origin.0)).clamp(0.0, VP_W);
                                                let ay = (f32::from(ev.position.y) - f32::from(origin.1)).clamp(0.0, VP_H);
                                                zoom_around(&mut s, (1.0 + ev.delta).max(0.5), ax, ay);
                                                *guard = Some(s);
                                            } }
                                        });
                                        cx.stop_propagation();
                                        cx.notify();
                                    }))
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, _w, cx| {
                                        cx.stop_propagation();
                                        if ev.click_count == 2 {
                                            // Toggle 100% natural size vs Fit
                                            OPEN_IMAGE_MODAL.with(|m| {
                                                { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() {
                                                    if (s.zoom - 1.0).abs() < 0.02 {
                                                        let (z, px_, py_) = fit_view(&s.image);
                                                        s.zoom = z; s.pan_x = px_; s.pan_y = py_;
                                                    } else {
                                                        { let f = 1.0 / s.zoom; zoom_around(&mut s, f, VP_W/2.0, VP_H/2.0); } // zoom -> 1.0 around center
                                                    }
                                                    *guard = Some(s);
                                                } }
                                            });
                                            cx.notify();
                                            return;
                                        }
                                        OPEN_IMAGE_MODAL.with(|m| {
                                            { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() {
                                                s.dragging = true;
                                                s.drag_last_x = f32::from(ev.position.x);
                                                s.drag_last_y = f32::from(ev.position.y);
                                                *guard = Some(s);
                                            } }
                                        });
                                        cx.notify();
                                    }))
                                    .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _w, cx| {
                                        let mut moved = false;
                                        OPEN_IMAGE_MODAL.with(|m| {
                                            { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() {
                                                if s.dragging {
                                                    s.pan_x += f32::from(ev.position.x) - s.drag_last_x;
                                                    s.pan_y += f32::from(ev.position.y) - s.drag_last_y;
                                                    s.drag_last_x = f32::from(ev.position.x);
                                                    s.drag_last_y = f32::from(ev.position.y);
                                                    moved = true;
                                                }
                                                *guard = Some(s);
                                            } }
                                        });
                                        if moved { cx.stop_propagation(); cx.notify(); }
                                    }))
                                    .on_mouse_up(MouseButton::Left, cx.listener(|this, ev: &MouseUpEvent, _w, cx| {
                                        OPEN_IMAGE_MODAL.with(|m| {
                                            { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { s.dragging = false; *guard = Some(s); } }
                                        });
                                        cx.notify();
                                    }))
                                    .on_mouse_up_out(MouseButton::Left, cx.listener(|this, ev: &MouseUpEvent, _w, cx| {
                                        OPEN_IMAGE_MODAL.with(|m| {
                                            { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { s.dragging = false; *guard = Some(s); } }
                                        });
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(st.pan_x))
                                            .top(px(st.pan_y))
                                            .w(px(disp_w))
                                            .h(px(disp_h))
                                            .child(img(path_buf).w(px(disp_w)).h(px(disp_h)).object_fit(ObjectFit::Contain))
                                    )
                                    // Origin probe canvas: tracks viewport top-left window coordinates
                                    .child(
                                        div().absolute().left(px(0.)).top(px(0.)).w(px(1.)).h(px(1.))
                                            .child(gpui_kit::canvas(
                                                |bounds: gpui_kit::Bounds<gpui_kit::Pixels>, _w, _cx| (bounds.origin.x, bounds.origin.y),
                                                |_, (ox, oy), _w, _cx| { ORIGIN_VP.with(|o| o.set((ox, oy))); },
                                            ).w_full().h_full())
                                    )
                            )
                            // Bottom toolbar: - | pct (reset) | + | 1:1 | fit | hints
                            .child(
                                div().w(px(VP_W)).px_3().py_1p5().border_t_1().border_color(p.c(&p.border_subtle))
                                    .flex().items_center().justify_between()
                                    .child(
                                        div().flex().items_center().gap_1()
                                            .child(tool_btn("z-out", "minus", p.c(&p.bg_hover), cx, |_, cx| {
                                                OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { zoom_around(&mut s, 0.8, VP_W/2.0, VP_H/2.0); *guard = Some(s); } } });
                                                cx.notify();
                                            }, p.c(&p.text_primary)))
                                            .child(
                                                div().id("zoom-pct-reset").cursor_pointer().px_2().py_1().rounded(px(4.)).bg(p.c(&p.bg_hover))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { let (z, px_, py_) = fit_view(&s.image); s.zoom = z; s.pan_x = px_; s.pan_y = py_; *guard = Some(s); } } });
                                                        cx.notify();
                                                    }))
                                                    .child(div().w(px(46.)).text_size(px(11.)).text_color(p.c(&p.text_primary)).flex().justify_center().child(pct_label))
                                            )
                                            .child(tool_btn("z-in", "plus", p.c(&p.bg_hover), cx, |_, cx| {
                                                OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { zoom_around(&mut s, 1.25, VP_W/2.0, VP_H/2.0); *guard = Some(s); } } });
                                                cx.notify();
                                            }, p.c(&p.text_primary)))
                                            .child(
                                                div().id("zoom-100").cursor_pointer().px_2().py_1().rounded(px(4.)).bg(p.c(&p.bg_hover))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { { let f = 1.0 / s.zoom; zoom_around(&mut s, f, VP_W/2.0, VP_H/2.0); } *guard = Some(s); } } });
                                                        cx.notify();
                                                    }))
                                                    .child(div().text_size(px(11.)).text_color(p.c(&p.text_secondary)).child("1:1"))
                                            )
                                            .child(
                                                div().id("zoom-fit").cursor_pointer().px_2().py_1().rounded(px(4.)).bg(p.c(&p.bg_hover))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        OPEN_IMAGE_MODAL.with(|m| { { let mut guard = m.borrow_mut(); if let Some(mut s) = guard.take() { let (z, px_, py_) = fit_view(&s.image); s.zoom = z; s.pan_x = px_; s.pan_y = py_; *guard = Some(s); } } });
                                                        cx.notify();
                                                    }))
                                                    .child(div().text_size(px(11.)).text_color(p.c(&p.text_secondary)).child("Fit"))
                                            )
                                    )
                                    .child(div().text_size(px(10.5)).text_color(p.c(&p.text_muted)).child("滚轮缩放 | 拖拽平移 | 双击 1:1/适应"))
                            )
                    )
            )
            .into_any_element()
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
