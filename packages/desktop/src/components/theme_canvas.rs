//! Generative Art UI — theme background & decorative material renderer.
//!
//! Wiring (done by the main program owner):
//! 1. Add `pub mod theme_canvas;` to `src/components/mod.rs`.
//! 2. Insert `theme_canvas::render_theme_background(&p, w, h)` as the first child of the root
//!    `.relative()` container in `src/app.rs` (or the conversation area container).
//! 3. For message card accent bars, call `theme_canvas::message_bar(&p, 0.0)` or
//!    `p.accent_bar_gradient()` (see `theme-art-engine-report.md`).

use gpui_kit::{
    ParentElement,
    canvas, div, fill, linear_color_stop, linear_gradient, point, px, size, AnyElement, Background,
    Bounds, Hsla, IntoElement, PathBuilder, Pixels, Styled, Window,
};

use crate::theme::{parse_hex_hsla, BgShape, GradientStop, ThemePalette};

/// Entry point for the global background decoration layer.
///
/// - Absolutely positioned at `(0, 0)` with size `(width_px, height_px)` (clamped >= 1px).
/// - Click-through: neither the outer `div()` nor the inner `canvas()` has an element `id`,
///   mouse listener, cursor, hover/group handler, or non-Normal `HitboxBehavior`, so GPUI's
///   `should_insert_hitbox` returns `false` and never inserts a hitbox for this layer.
/// - Legacy themes (all art fields `None` / empty) render a single solid quad of `bg_window`
///   (or `bg_base` if `bg_window` has alpha < 1) and nothing else.
#[allow(dead_code)]
pub fn render_theme_background(p: &ThemePalette, width_px: f32, height_px: f32) -> AnyElement {
    render_theme_background_sized(p, width_px, height_px, false)
}

/// Resize-proof variant of `render_theme_background`: fills its parent (`inset_0` + `size_full`)
/// and measures the live `canvas` bounds each frame, so window resizes need no manual width/height
/// parameter updates. Recommended when placing directly inside an `.absolute().inset_0()` wrapper
/// or as the first child of a `.relative().size_full()` container in `app.rs`.
pub fn render_theme_background_fill(p: &ThemePalette) -> AnyElement {
    render_theme_background_sized(p, 0.0, 0.0, true)
}

fn render_theme_background_sized(p: &ThemePalette, width_px: f32, height_px: f32, fill_parent: bool) -> AnyElement {
    let palette = p.clone();
    let mut layer = div().absolute().left(px(0.)).top(px(0.)).overflow_hidden();
    if fill_parent {
        layer = layer.inset_0().size_full();
    } else {
        let w = if width_px.is_finite() { width_px.max(1.0) } else { 1280.0 };
        let h = if height_px.is_finite() { height_px.max(1.0) } else { 800.0 };
        layer = layer.w(px(w)).h(px(h));
    }

    layer
        .child(
            canvas(
                move |_bounds, _window, _cx| (),
                move |bounds, _prepaint, window, _cx| {
                    let w = f32::from(bounds.size.width).max(1.0);
                    let h = f32::from(bounds.size.height).max(1.0);
                    paint_background_scene(&palette, w, h, window);
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Left message-card accent bar helper.
///
/// - With `card_accent_style.gradient_colors` (>= 2 colors), paints a blue-pink gradient bar.
/// - Without `card_accent_style`, falls back to a solid `border_strong` bar for legacy themes.
/// - Pass `height_px <= 0.0` to use `.self_stretch()` inside a `.flex_row()` card (recommended).
#[allow(dead_code)]
pub fn message_bar(p: &ThemePalette, height_px: f32) -> AnyElement {
    let width_px = p.accent_bar_width();
    let bg: Background = match p.accent_bar_gradient() {
        Some(g) => g,
        None => p.c(&p.border_strong).into(),
    };

    let bar = div()
        .w(px(width_px))
        .flex_shrink_0()
        .rounded_full()
        .bg(bg);
    if height_px > 0.0 {
        bar.h(px(height_px)).into_any_element()
    } else {
        bar.self_stretch().into_any_element()
    }
}

/// Header background helper for special cards / title bars with `header_gradient_stops`.
/// Legacy themes get solid `bg_card` with `card_opacity` applied.
#[allow(dead_code)]
pub fn header_background(p: &ThemePalette) -> Background {
    p.header_gradient()
        .unwrap_or_else(|| p.card_bg().into())
}

fn paint_background_scene(p: &ThemePalette, w: f32, h: f32, window: &mut Window) {
    // 1. Opaque base fill (`bg_window`, or `bg_base` when `bg_window` has alpha < 1).
    let base_c = p.c(&p.bg_window);
    let base_fill: Background = if base_c.a < 1.0 {
        p.c(&p.bg_base).into()
    } else {
        base_c.into()
    };
    paint_solid_rect(0.0, 0.0, w, h, base_fill, window);

    // 2. Main linear gradient (supports 2..N stops with exact CSS geometry).
    if let Some(g) = &p.bg_gradient {
        let stops: Vec<(Hsla, f32)> = normalized_stops(&g.stops, base_c);
        paint_css_multi_stop_rect(0.0, 0.0, w, h, g.angle_deg, &stops, window);
    }

    // 3. Shapes in declared order.
    for shape in &p.bg_shapes {
        paint_shape(shape, w, h, window);
    }
}

fn paint_shape(shape: &BgShape, w: f32, h: f32, window: &mut Window) {
    let kind = shape.kind.trim().to_ascii_lowercase();
    let op = shape.opacity.unwrap_or(1.0).clamp(0.0, 1.0);
    match kind.as_str() {
        "stripe_band" => {
            let band_len = (shape.width_pct.unwrap_or(170.0) / 100.0) * (w * w + h * h).sqrt();
            let band_h = (shape.height_pct.unwrap_or(18.0) / 100.0) * h;
            if band_len <= 0.0 || band_h <= 0.0 {
                return;
            }
            // `angle_deg` = clockwise angle of the band's long axis in screen coordinates
            // (e.g. -24.0 rises gently from lower-left toward upper-right).
            let angle_deg = shape.angle_deg.unwrap_or(-24.0);
            let rad = angle_deg.to_radians();
            let (ux, uy) = (rad.cos(), rad.sin());
            let cx = (shape.x_pct.unwrap_or(50.0) / 100.0) * w;
            let cy = (shape.y_pct.unwrap_or(50.0) / 100.0) * h
                + (shape.y_offset_pct.unwrap_or(0.0) / 100.0) * h;

            let half_l = band_len * 0.5;
            let a = (cx - ux * half_l, cy - uy * half_l);
            let b = (cx + ux * half_l, cy + uy * half_l);

            if let Some(colors) = &shape.colors {
                if !colors.is_empty() {
                    // Along-band multi-stop gradient. Soften endpoints so band edges fade into the
                    // background instead of leaving hard ends: first/last stops fade to alpha 0
                    // unless explicitly already transparent? Keep authored colors verbatim so
                    // alpha control stays fully deterministic; use smoothstep-style distribution
                    // of stop positions for >= 3 stops only as authored evenly spaced.
                    let n = colors.len();
                    let stops: Vec<(Hsla, f32)> = if n == 1 {
                        let c = with_opacity(parse_hex_hsla(&colors[0]), op);
                        vec![(c, 0.0), (c, 1.0)]
                    } else {
                        colors
                            .iter()
                            .enumerate()
                            .map(|(i, c)| {
                                (with_opacity(parse_hex_hsla(c), op), i as f32 / (n - 1) as f32)
                            })
                            .collect()
                    };
                    paint_oriented_multi_stop(a, b, band_h * 0.5, &stops, true, window);
                    return;
                }
            }

            let color_str = shape.color.as_deref().unwrap_or("#ffffff");
            let col = with_opacity(parse_hex_hsla(color_str), op);
            if col.a <= 0.0005 {
                return;
            }
            let quad = rect_corners(a, b, band_h * 0.5);
            paint_polygon(&quad, col.into(), window);
        }
        "orb" | "glow" => {
            let radius = (shape.radius_pct.unwrap_or(32.0) / 100.0) * w.min(h);
            if radius <= 1.0 {
                return;
            }
            let cx = (shape.x_pct.unwrap_or(50.0) / 100.0) * w;
            let cy = (shape.y_pct.unwrap_or(50.0) / 100.0) * h;
            let base = parse_hex_hsla(shape.color.as_deref().unwrap_or("#55cdfc"));
            paint_radial_orb(cx, cy, radius, base, op, window);
        }
        "dots" => {
            let spacing = shape.spacing_px.unwrap_or(36.0).max(12.0);
            let r = (shape.stroke_px.unwrap_or(1.4) * 0.5).max(0.5);
            let base = parse_hex_hsla(shape.color.as_deref().unwrap_or("#ffffff"));
            let col = with_opacity(base, op);
            if col.a <= 0.001 {
                return;
            }
            let cols_n = (w / spacing).ceil() as usize + 1;
            let rows_n = (h / spacing).ceil() as usize + 1;
            if cols_n.saturating_mul(rows_n) > 12_000 {
                return;
            }
            for iy in 0..rows_n {
                for ix in 0..cols_n {
                    let x = ix as f32 * spacing;
                    let y = iy as f32 * spacing;
                    paint_solid_circle(x, y, r, col, window);
                }
            }
        }
        "grid" => {
            let spacing = shape.spacing_px.unwrap_or(40.0).max(12.0);
            let thick = shape.stroke_px.unwrap_or(1.0).max(0.5);
            let base = parse_hex_hsla(shape.color.as_deref().unwrap_or("#ffffff"));
            let col = with_opacity(base, op);
            if col.a <= 0.001 {
                return;
            }
            let count = ((w.max(h) / spacing) as usize) + 2;
            if count > 1_000 {
                return;
            }
            let mut i = 0;
            while (i as f32) * spacing <= w + 1.0 {
                let x = (i as f32) * spacing;
                paint_solid_rect(x, 0.0, thick, h, col.into(), window);
                i += 1;
            }
            let mut j = 0;
            while (j as f32) * spacing <= h + 1.0 {
                let y = (j as f32) * spacing;
                paint_solid_rect(0.0, y, w, thick, col.into(), window);
                j += 1;
            }
        }
        _ => {}
    }
}

fn with_opacity(mut c: Hsla, factor: f32) -> Hsla {
    c.a = (c.a * factor).clamp(0.0, 1.0);
    c
}

fn paint_solid_rect(x: f32, y: f32, w: f32, h: f32, bg: Background, window: &mut Window) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let b: Bounds<Pixels> = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
    window.paint_quad(fill(b, bg));
}

fn paint_solid_circle(cx: f32, cy: f32, r: f32, col: Hsla, window: &mut Window) {
    let b: Bounds<Pixels> = Bounds::new(point(px(cx - r), px(cy - r)), size(px(2.0 * r), px(2.0 * r)));
    window.paint_quad(fill(b, col).corner_radii(px(r)));
}

fn paint_polygon(corners: &[(f32, f32); 4], bg: Background, window: &mut Window) {
    let mut pb = PathBuilder::fill();
    pb.add_polygon(
        &[
            point(px(corners[0].0), px(corners[0].1)),
            point(px(corners[1].0), px(corners[1].1)),
            point(px(corners[2].0), px(corners[2].1)),
            point(px(corners[3].0), px(corners[3].1)),
        ],
        true,
    );
    if let Ok(path) = pb.build() {
        window.paint_path(path, bg);
    }
}

fn rect_corners(a: (f32, f32), b: (f32, f32), half_perp: f32) -> [(f32, f32); 4] {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len = (dx * dx + dy * dy).sqrt().max(1e-3);
    let (ux, uy) = (dx / len, dy / len);
    let (px_, py_) = (-uy, ux);
    [
        (a.0 + px_ * half_perp, a.1 + py_ * half_perp),
        (b.0 + px_ * half_perp, b.1 + py_ * half_perp),
        (b.0 - px_ * half_perp, b.1 - py_ * half_perp),
        (a.0 - px_ * half_perp, a.1 - py_ * half_perp),
    ]
}

fn normalized_stops(stops: &[GradientStop], fallback: Hsla) -> Vec<(Hsla, f32)> {
    if stops.is_empty() {
        return vec![(fallback, 0.0), (fallback, 1.0)];
    }
    let mut v: Vec<(Hsla, f32)> = stops
        .iter()
        .map(|s| (parse_hex_hsla(&s.color), s.position.clamp(0.0, 1.0)))
        .collect();
    v.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    if v.len() == 1 {
        v.push((v[0].0, 1.0));
        v[0].1 = 0.0;
    }
    for i in 1..v.len() {
        if v[i].1 <= v[i - 1].1 {
            v[i].1 = (v[i - 1].1 + 1e-4).min(1.0);
        }
    }
    v
}

/// Paint a CSS-angle linear gradient on an axis-aligned rectangle with N >= 2 stops.
/// Uses the exact CSS gradient axis endpoints for GPUI's shader formula so intermediate stops
/// land at their authored positions to < 1e-5.
fn paint_css_multi_stop_rect(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    angle_deg: f32,
    stops: &[(Hsla, f32)],
    window: &mut Window,
) {
    if stops.len() < 2 {
        let c = stops.first().map(|s| s.0).unwrap_or(gpui_kit::transparent_black());
        paint_solid_rect(x, y, w, h, c.into(), window);
        return;
    }
    if stops.len() == 2 {
        let bg = linear_gradient(
            angle_deg,
            linear_color_stop(stops[0].0, stops[0].1),
            linear_color_stop(stops[1].0, stops[1].1),
        );
        paint_solid_rect(x, y, w, h, bg, window);
        return;
    }

    // Replicate GPUI 0.3.0 shader's CSS direction + span (bounds-centered axis of length `extent`):
    let rad = ((angle_deg % 360.0) - 90.0).to_radians();
    let (mut dx, mut dy) = (rad.cos(), rad.sin());
    if w > h {
        dy *= h / w;
    } else {
        dx *= w / h;
    }
    let dl = (dx * dx + dy * dy).sqrt().max(1e-6);
    let (ux, uy) = (dx / dl, dy / dl);
    let extent = if dx.abs() > dy.abs() { w } else { h };
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let a = (cx - ux * extent * 0.5, cy - uy * extent * 0.5);
    let b = (cx + ux * extent * 0.5, cy + uy * extent * 0.5);

    let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
    let mut max_perp = 0.0f32;
    for c in &corners {
        let pr = ((c.0 - cx) * -uy + (c.1 - cy) * ux).abs();
        if pr > max_perp {
            max_perp = pr;
        }
    }
    paint_oriented_multi_stop(a, b, max_perp, stops, true, window);
}

/// Paint multi-stop gradient along explicit axis `a` -> `b` with perpendicular half-width
/// `half_perp`. When `seamless` is true, adjacent segments overlap by 0.3% along the axis and
/// extrapolate their colors slightly so antialiased polygon edges never show dark seam lines.
fn paint_oriented_multi_stop(
    a: (f32, f32),
    b: (f32, f32),
    half_perp: f32,
    stops: &[(Hsla, f32)],
    seamless: bool,
    window: &mut Window,
) {
    if stops.len() == 1 {
        let c = rect_corners(a, b, half_perp);
        paint_polygon(&c, stops[0].0.into(), window);
        return;
    }
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let length = (dx * dx + dy * dy).sqrt().max(1e-3);
    let (ux, uy) = (dx / length, dy / length);
    let (nx, ny) = (-uy, ux);
    let mx = (a.0 + b.0) * 0.5;
    let my = (a.1 + b.1) * 0.5;

    let eval_color_at = |u: f32| -> Hsla {
        let u = u.clamp(0.0, 1.0);
        for k in 0..stops.len().saturating_sub(1) {
            let (p0, p1) = (stops[k].1, stops[k + 1].1);
            if u <= p1 || k + 2 == stops.len() {
                let span = (p1 - p0).max(1e-5);
                let f = ((u - p0) / span).clamp(0.0, 1.0);
                return lerp_hsla(stops[k].0, stops[k + 1].0, f);
            }
        }
        stops.last().map(|s| s.0).unwrap_or(gpui_kit::transparent_black())
    };

    for i in 0..stops.len() - 1 {
        let (orig_p0, orig_p1) = (stops[i].1, stops[i + 1].1);
        let span_global = (orig_p1 - orig_p0).max(1e-5);
        let pad = if seamless { span_global * 0.004 } else { 0.0 };
        let seg_p0 = (orig_p0 - pad).max(0.0);
        let seg_p1 = (orig_p1 + pad).min(1.0).max(seg_p0 + 1e-5);
        let span = (seg_p1 - seg_p0).max(1e-5);

        let c_start = eval_color_at(seg_p0);
        let c_end = eval_color_at(seg_p1);

        let s0 = (seg_p0 - 0.5) * length;
        let s1 = (seg_p1 - 0.5) * length;
        let c00 = (mx + ux * s0 + nx * half_perp, my + uy * s0 + ny * half_perp);
        let c10 = (mx + ux * s1 + nx * half_perp, my + uy * s1 + ny * half_perp);
        let c11 = (mx + ux * s1 - nx * half_perp, my + uy * s1 - ny * half_perp);
        let c01 = (mx + ux * s0 - nx * half_perp, my + uy * s0 - ny * half_perp);
        let poly = [c00, c10, c11, c01];

        let min_x = poly.iter().map(|c| c.0).fold(f32::INFINITY, f32::min);
        let max_x = poly.iter().map(|c| c.0).fold(f32::NEG_INFINITY, f32::max);
        let min_y = poly.iter().map(|c| c.1).fold(f32::INFINITY, f32::min);
        let max_y = poly.iter().map(|c| c.1).fold(f32::NEG_INFINITY, f32::max);
        let bw = (max_x - min_x).max(0.5);
        let bh = (max_y - min_y).max(0.5);

        // Choose `seg_css_angle` so GPUI's shader direction vector is exactly parallel to (ux, uy).
        let rad = if bw > bh {
            (uy * bw).atan2(ux * bh)
        } else {
            (uy * (bw / bh)).atan2(ux)
        };
        let css_angle = rad.to_degrees() + 90.0;
        let (mut sx, mut sy) = (rad.cos(), rad.sin());
        if bw > bh {
            sy *= bh / bw;
        } else {
            sx *= bw / bh;
        }
        let dl = (sx * sx + sy * sy).sqrt().max(1e-6);
        let (vx, vy) = (sx / dl, sy / dl);
        let extent = if sx.abs() > sy.abs() { bw } else { bh };
        let cb_x = (min_x + max_x) * 0.5;
        let cb_y = (min_y + max_y) * 0.5;

        // Local stop percentages [fp0, fp1] mapping position(seg_p0) -> 0 and position(seg_p1) -> 1:
        // shader t = dot(pos - bc, dir)/(dl*extent*span_local) + (0.5 - fp0)/span_local
        let dot_m = (mx - cb_x) * vx + (my - cb_y) * vy;
        let fp0 = 0.5 + (dot_m + s0) / extent;
        let fp1 = fp0 + span * length / extent;
        // GPUI's shader reads `colors[i].percentage` raw and only saturates the final `t`, so
        // local percentages slightly outside [0, 1] are supported natively for overlap padding.
        let bg = linear_gradient(
            css_angle,
            linear_color_stop(c_start, fp0),
            linear_color_stop(c_end, fp1),
        );
        paint_polygon(&poly, bg, window);
    }
}

fn lerp_hsla(a: Hsla, b: Hsla, f: f32) -> Hsla {
    let ra = gpui_kit::Rgba::from(a);
    let rb = gpui_kit::Rgba::from(b);
    let mix = |x: f32, y: f32| (x + (y - x) * f).clamp(0.0, 1.0);
    gpui_kit::Hsla::from(gpui_kit::Rgba {
        r: mix(ra.r, rb.r),
        g: mix(ra.g, rb.g),
        b: mix(ra.b, rb.b),
        a: mix(ra.a, rb.a),
    })
}

/// Paint a soft radial glow orb using concentric circles with analytically solved per-ring alpha
/// so the accumulated alpha follows a smooth quartic falloff `(1 - r^2)^2` with no banding.
fn paint_radial_orb(cx: f32, cy: f32, radius: f32, base: Hsla, opacity_mult: f32, window: &mut Window) {
    let peak_a = (base.a * opacity_mult).clamp(0.0, 1.0);
    if peak_a <= 0.001 {
        return;
    }
    let layers: usize = 28;
    let mut larger_acc = 0.0f32;
    for i in (1..=layers).rev() {
        let r_outer = radius * (i as f32 / layers as f32);
        let r_inner = radius * ((i - 1) as f32 / layers as f32);
        let r_mid_norm = ((r_outer + r_inner) * 0.5 / radius).clamp(0.0, 1.0);
        let falloff = 1.0 - r_mid_norm * r_mid_norm;
        let target = peak_a * falloff * falloff;
        let a_ring = ((target - larger_acc) / (1.0 - larger_acc).max(1e-4)).clamp(0.0, 1.0);
        let mut c = base;
        c.a = a_ring;
        paint_solid_circle(cx, cy, r_outer, c, window);
        larger_acc = (a_ring + larger_acc * (1.0 - a_ring)).clamp(0.0, 1.0);
    }
}
