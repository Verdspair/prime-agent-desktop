use gpui_kit::{div, prelude::*, px, rgba, rgb, AnyElement, Background, Hsla};
use serde::{Deserialize, Serialize};

/// Shared border-radius tokens for consistent elevation across controls, cards, and overlays.
#[allow(dead_code)]
pub const RADIUS_SM: f32 = 4.0;
#[allow(dead_code)]
pub const RADIUS_MD: f32 = 6.0;
#[allow(dead_code)]
pub const RADIUS_LG: f32 = 8.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThemePalette {
    pub name: String,
    pub bg_window: String,
    pub bg_sidebar: String,
    pub bg_base: String,
    pub bg_card: String,
    pub bg_elevated: String,
    pub bg_input: String,
    pub bg_hover: String,
    pub bg_active: String,
    pub bg_selected: String,
    pub border_subtle: String,
    pub border_strong: String,
    pub border_focus: String,
    pub text_primary: String,
    pub text_secondary: String,
    pub text_muted: String,
    pub text_faint: String,
    pub accent: String,
    pub accent_soft: String,
    pub agent_msg: String,
    pub agent_msg_bg: String,
    pub sibling: String,
    pub sibling_bg: String,
    pub success: String,
    pub warning: String,
    pub error: String,
    pub running: String,
    pub idle: String,
    pub diff_add_bg: String,
    pub diff_add_text: String,
    pub diff_del_bg: String,
    pub diff_del_text: String,
    pub code_bg: String,
    pub code_kw: String,
    pub code_str: String,
    pub code_fn: String,
    pub code_num: String,
    pub code_comment: String,

    // ---- Generative Art UI extensions (all optional / defaulted for backward compatibility) ----
    /// Global main background linear gradient. When None, falls back to solid `bg_window` / `bg_base`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_gradient: Option<BgGradient>,
    /// Background decorative shapes (stripe_band, orb/glow, grid/dots). Empty for legacy themes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bg_shapes: Vec<BgShape>,
    /// Surface material parameters (card/pane/sidebar transparency, header gradient).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_style: Option<SurfaceStyle>,
    /// Message card left accent bar style (two/multi-stop blue-pink gradient).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_accent_style: Option<CardAccentStyle>,
}

/// A single color stop in a linear gradient.
/// `position` is normalized along the gradient axis in `0.0..=1.0`.
/// `color` supports `#rrggbb`, `#rrggbbaa`, `#rgb`, `#rgba`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GradientStop {
    pub color: String,
    pub position: f32,
}

/// Linear gradient descriptor (CSS angle convention: 0 = bottom->top, 90 = left->right, 180 = top->bottom).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BgGradient {
    pub angle_deg: f32,
    pub stops: Vec<GradientStop>,
}

/// A generative background decoration primitive.
///
/// Supported `kind` values:
/// - `"stripe_band"`: rotated diagonal ribbon (Trans flag stripe band).
///   Fields: `color` (solid, supports `#rrggbbaa`) OR `colors` (multi-stop gradient stops), `angle_deg`
///   (clockwise rotation of the band's long axis in degrees, e.g. `-24.0` tilts up to the right),
///   `width_pct` (band length as % of viewport diagonal, default `170.0`),
///   `height_pct` (band thickness as % of viewport height, default `18.0`),
///   `x_pct` (band center X as % of viewport width, default `50.0`),
///   `y_pct` (band center Y as % of viewport height, default `50.0`; alias `y_offset_pct` adds an offset).
/// - `"orb"` / `"glow"`: soft radial glow / aurora cloud rendered with multi-stop concentric radial falloff.
///   Fields: `color`, `x_pct` (default `50.0`), `y_pct` (default `50.0`),
///   `radius_pct` (radius as % of `min(width, height)`, default `35.0`),
///   `opacity` (extra alpha multiplier in `0.0..=1.0`, default `1.0`).
/// - `"grid"` / `"dots"`: ultra-subtle coordinate lattice.
///   Fields: `color`, `opacity` (default `0.05`), `spacing_px` (default `32.0`), `stroke_px` (default `1.2`).
///   `"grid"` draws hairlines; `"dots"` draws small points at intersections.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BgShape {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colors: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle_deg: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_offset_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opacity: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spacing_px: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_px: Option<f32>,
}

/// Surface material parameters for translucent glass cards, panes and headers.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SurfaceStyle {
    /// Opacity multiplier applied to `bg_card` when painting card surfaces (`0.0..=1.0`, default `1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_opacity: Option<f32>,
    /// Opacity multiplier applied to `bg_base` for conversation pane bodies (defaults to `card_opacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_opacity: Option<f32>,
    /// Opacity multiplier applied to `bg_sidebar` (defaults to `card_opacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_opacity: Option<f32>,
    /// Opacity multiplier applied to `bg_input` (defaults to `card_opacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_opacity: Option<f32>,
    /// Optional header micro-gradient stops (e.g. card headers or pane title bars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_gradient_stops: Option<Vec<GradientStop>>,
    /// Angle for `header_gradient_stops` (CSS convention, default `90.0` = left-to-right).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_gradient_angle_deg: Option<f32>,
}

/// Message card left accent bar style (e.g. sky-blue top to soft-pink bottom).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CardAccentStyle {
    /// Ordered gradient colors from start to end (>= 2 entries recommended; 1 falls back to solid).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gradient_colors: Option<Vec<String>>,
    /// CSS angle in degrees (default `180.0` = top-to-bottom).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub angle_deg: Option<f32>,
    /// Preferred accent bar width in px (default `3.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_px: Option<f32>,
}

/// Parse a hex color supporting `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa` (alpha preserved).
pub fn parse_hex_hsla(hex_str: &str) -> Hsla {
    let h = hex_str.trim().trim_start_matches('#');
    match h.len() {
        8 => {
            let u = u32::from_str_radix(h, 16).unwrap_or(0xffff_ffff);
            rgba(u).into()
        }
        6 => {
            let u = u32::from_str_radix(h, 16).unwrap_or(0xff_ffff);
            rgb(u).into()
        }
        4 | 3 => {
            let mut expanded = String::with_capacity(8);
            for ch in h.chars() {
                expanded.push(ch);
                expanded.push(ch);
            }
            if expanded.len() == 6 {
                expanded.push_str("ff");
            }
            let u = u32::from_str_radix(&expanded, 16).unwrap_or(0xffff_ffff);
            rgba(u).into()
        }
        _ => {
            let u = u32::from_str_radix(h, 16).unwrap_or(0xff_ffff);
            rgb(u).into()
        }
    }
}

fn normalize_stops(stops: &[GradientStop], fallback: Hsla) -> Vec<(Hsla, f32)> {
    if stops.is_empty() {
        return vec![(fallback, 0.0), (fallback, 1.0)];
    }
    let mut v: Vec<(Hsla, f32)> = stops
        .iter()
        .map(|s| (parse_hex_hsla(&s.color), s.position.clamp(0.0, 1.0)))
        .collect();
    v.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    if v.len() == 1 {
        let c = v[0].0;
        v.push((c, (v[0].1 + 0.001).min(1.0)));
    }
    v
}

/// Build a `Background` for the first/last stop (2-stop GPUI primitive).
/// Multi-stop expansion with exact CSS geometry is provided by `crate::theme_canvas` when wired,
/// and by segment decomposition in `multi_stop_segment_backgrounds` for canvas rendering.
pub fn two_stop_background(angle_deg: f32, stops: &[(Hsla, f32)]) -> Background {
    let first = stops.first().map(|s| (s.0, s.1)).unwrap_or((gpui_kit::transparent_black(), 0.0));
    let last = stops.last().map(|s| (s.0, s.1)).unwrap_or(first);
    gpui_kit::linear_gradient(
        angle_deg,
        gpui_kit::linear_color_stop(first.0, first.1),
        gpui_kit::linear_color_stop(last.0, last.1),
    )
}

impl ThemePalette {
    pub fn c(&self, hex_str: &str) -> Hsla {
        parse_hex_hsla(hex_str)
    }

    /// Surface background helper for cards: applies `surface_style.card_opacity` (1.0 for legacy themes).
    pub fn card_bg(&self) -> Hsla {
        let op = self.surface_style.as_ref()
            .and_then(|s| s.card_opacity)
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        self.c(&self.bg_card).alpha(op)
    }

    /// Surface background helper for main pane bodies (`bg_base` with `pane_opacity` / `card_opacity`).
    pub fn pane_bg(&self) -> Hsla {
        let op = self.surface_style.as_ref()
            .and_then(|s| s.pane_opacity.or(s.card_opacity))
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        self.c(&self.bg_base).alpha(op)
    }

    /// Surface background helper for sidebar (`bg_sidebar` with `sidebar_opacity` / `card_opacity`).
    pub fn sidebar_bg(&self) -> Hsla {
        let op = self.surface_style.as_ref()
            .and_then(|s| s.sidebar_opacity.or(s.card_opacity))
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        self.c(&self.bg_sidebar).alpha(op)
    }

    /// Surface background helper for input fields (`bg_input` with `input_opacity` / `card_opacity`).
    #[allow(dead_code)]
    pub fn input_bg(&self) -> Hsla {
        let op = self.surface_style.as_ref()
            .and_then(|s| s.input_opacity.or(s.card_opacity))
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        self.c(&self.bg_input).alpha(op)
    }

    /// Full multi-stop accent bar definition `(angle_deg, stops)` preserving all middle stops.
    pub fn accent_bar_stops(&self) -> Option<(f32, Vec<(Hsla, f32)>)> {
        let style = self.card_accent_style.as_ref()?;
        let colors = style.gradient_colors.as_ref()?;
        if colors.len() < 2 {
            return None;
        }
        let angle = style.angle_deg.unwrap_or(180.0);
        let n = (colors.len() - 1) as f32;
        let stops: Vec<(Hsla, f32)> = colors
            .iter()
            .enumerate()
            .map(|(i, c)| (parse_hex_hsla(c), i as f32 / n))
            .collect();
        Some((angle, stops))
    }

    /// Return a 2-stop `Background` for the left message accent bar (used by legacy 2-stop callers).
    /// Multi-stop cards should prefer `render_accent_bar()` to preserve middle stops.
    pub fn accent_bar_gradient(&self) -> Option<Background> {
        let (angle, stops) = self.accent_bar_stops()?;
        Some(two_stop_background(angle, &stops))
    }

    /// Accent bar background with explicit fallback color for legacy themes:
    /// returns the configured gradient when present, otherwise solid `fallback`.
    #[allow(dead_code)]
    pub fn accent_bar_or(&self, fallback: Hsla) -> Background {
        self.accent_bar_gradient().unwrap_or_else(|| fallback.into())
    }

    /// Render the left message accent bar for user messages, preserving all multi-stop colors
    /// (e.g. sky-blue -> light-blue -> soft-pink -> pink) via stacked gradient segments.
    pub fn render_accent_bar(&self, fallback: Hsla) -> AnyElement {
        let width_px = self.accent_bar_width();
        if let Some((angle, stops)) = self.accent_bar_stops() {
            if stops.len() > 2 {
                let mut col = div()
                    .w(px(width_px))
                    .self_stretch()
                    .flex_shrink_0()
                    .rounded_full()
                    .overflow_hidden()
                    .flex()
                    .flex_col();
                for pair in stops.windows(2) {
                    let c0 = pair[0].0;
                    let c1 = pair[1].0;
                    let span = (pair[1].1 - pair[0].1).max(0.01);
                    let seg_bg = gpui_kit::linear_gradient(
                        angle,
                        gpui_kit::linear_color_stop(c0, 0.0),
                        gpui_kit::linear_color_stop(c1, 1.0),
                    );
                    col = col.child(div().w_full().flex_grow(span).flex_basis(px(0.)).bg(seg_bg));
                }
                return col.into_any_element();
            }
            return div()
                .w(px(width_px))
                .self_stretch()
                .flex_shrink_0()
                .rounded_full()
                .bg(two_stop_background(angle, &stops))
                .into_any_element();
        }
        div()
            .w(px(width_px))
            .self_stretch()
            .flex_shrink_0()
            .rounded_full()
            .bg(fallback)
            .into_any_element()
    }

    /// Semantic accent bar for inter-agent messages (`agent_msg` vs `sibling`):
    /// preserves the semantic `role_color` distinction even on themes with `card_accent_style`
    /// so user messages, parent/child messages, and sibling messages never collapse into one bar.
    pub fn role_accent_bar(&self, role_color: Hsla) -> Background {
        if self.card_accent_style.is_some() {
            let bottom = role_color.alpha((role_color.a * 0.68).clamp(0.45, 1.0));
            gpui_kit::linear_gradient(
                180.0,
                gpui_kit::linear_color_stop(role_color, 0.0),
                gpui_kit::linear_color_stop(bottom, 1.0),
            )
        } else {
            role_color.into()
        }
    }

    /// Preferred accent bar width in logical pixels (defaults to 3.0 when `card_accent_style` is set).
    pub fn accent_bar_width(&self) -> f32 {
        self.card_accent_style.as_ref()
            .and_then(|s| s.width_px)
            .unwrap_or(3.0)
            .max(1.0)
    }

    /// Full multi-stop header micro-gradient `(angle_deg, stops)` preserving all middle stops.
    #[allow(dead_code)]
    pub fn header_gradient_stops(&self) -> Option<(f32, Vec<(Hsla, f32)>)> {
        let s = self.surface_style.as_ref()?;
        let stops = s.header_gradient_stops.as_ref()?;
        if stops.len() < 2 {
            return None;
        }
        let norm = normalize_stops(stops, self.c(&self.bg_card));
        Some((s.header_gradient_angle_deg.unwrap_or(90.0), norm))
    }

    /// Optional header micro-gradient `Background` (2-stop endpoints, or None if fewer than 2 stops).
    pub fn header_gradient(&self) -> Option<Background> {
        let (angle, norm) = self.header_gradient_stops()?;
        Some(two_stop_background(angle, &norm))
    }
}
